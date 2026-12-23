import { fireEvent, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { AgentProfileDto, ProviderDto, RoleDto } from "../../lib/ipc/bindings.gen";
import { injectIpcCommands } from "../../lib/ipc/client";
import { renderWithProviders } from "../../test/helpers";
import { i18n } from "../../i18n";
import { RoleBindingPanel } from "./RoleBindingPanel";

const ok = <T,>(data: T) => ({ status: "ok" as const, data });

function provider(overrides: Partial<ProviderDto> = {}): ProviderDto {
  return {
    id: "prov-1",
    name: "gpt-main",
    protocol: "open_ai_compatible",
    baseUrl: "https://api.example.com/v1",
    hasKey: true,
    capabilities: ["chat"],
    isMaster: false,
    settings: { models: [{ id: "gpt-4o-mini", capabilities: ["reasoning"] }], enabled: true },
    ...overrides,
  };
}

function profile(overrides: Partial<AgentProfileDto> = {}): AgentProfileDto {
  return {
    id: "agent-1",
    name: "alpha",
    adapter: "cli",
    flavor: "claude_code",
    command: "claude",
    args: [],
    env: {},
    workingDir: null,
    enabled: true,
    modelId: null,
    createdAt: 1,
    updatedAt: 1,
    ...overrides,
  };
}

function role(overrides: Partial<RoleDto>): RoleDto {
  return {
    id: "role-x",
    name: "coder",
    providerId: null,
    providerIds: [],
    systemPromptOverride: null,
    toolAllowlist: [],
    requiredCapabilities: [],
    temperature: null,
    maxTokens: null,
    params: {},
    builtin: false,
    generated: false,
    ephemeral: false,
    source: null,
    createdAt: 1,
    updatedAt: 1,
    ...overrides,
  };
}

describe("RoleBindingPanel", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("en");
  });

  it("prefills from presetBinding in provider mode and submits with all overlay fields", async () => {
    const created = role({ id: "r1", name: "translator", providerId: "prov-1" });
    const upsertRole = vi.fn().mockResolvedValue(ok(created));
    injectIpcCommands({
      listProviders: vi.fn().mockResolvedValue(ok([provider()])),
      listAgentProfiles: vi.fn().mockResolvedValue(ok([profile()])),
      upsertRole,
    } as never);
    const onClose = vi.fn();
    renderWithProviders(
      <RoleBindingPanel
        presetBinding={{ mode: "provider", providerId: "prov-1" }}
        onClose={onClose}
      />,
    );

    fireEvent.change(await screen.findByLabelText(/^name$/i), { target: { value: "translator" } });
    fireEvent.change(screen.getByLabelText(/temperature/i), { target: { value: "0.3" } });
    fireEvent.change(screen.getByLabelText(/max tokens/i), { target: { value: "4096" } });
    const toolInput = screen.getByPlaceholderText("Empty = no restriction (all tools allowed)");
    fireEvent.change(toolInput, { target: { value: "read_file" } });
    fireEvent.keyDown(toolInput, { key: "Enter" });
    fireEvent.change(toolInput, { target: { value: "write_file" } });
    fireEvent.keyDown(toolInput, { key: "Enter" });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() =>
      expect(upsertRole).toHaveBeenCalledWith({
        name: "translator",
        providerId: "prov-1",
        providerIds: ["prov-1"],
        systemPromptOverride: null,
        toolAllowlist: ["read_file", "write_file"],
        requiredCapabilities: [],
        temperature: 0.3,
        maxTokens: 4096,
        // ADR-0049 D10: explicit nulls are the backend's delete markers.
        params: { agent_profile_id: null, model_id: null, memory: null },
      }),
    );
    expect(onClose).toHaveBeenCalled();
  });

  it("editing mode prefills from initialRole and locks the name input", async () => {
    const existing = role({
      id: "r2",
      name: "reviewer",
      providerId: null,
      params: { agent_profile_id: "agent-1" },
      temperature: 0.7,
      maxTokens: 2048,
      toolAllowlist: ["grep", "glob"],
      systemPromptOverride: "You are a reviewer.",
    });
    injectIpcCommands({
      listProviders: vi.fn().mockResolvedValue(ok([provider()])),
      listAgentProfiles: vi.fn().mockResolvedValue(ok([profile()])),
      upsertRole: vi.fn().mockResolvedValue(ok(existing)),
    } as never);
    renderWithProviders(<RoleBindingPanel initialRole={existing} onClose={vi.fn()} />);

    const nameInput = await screen.findByLabelText(/^name$/i);
    expect(nameInput).toBeDisabled();
    expect((nameInput as HTMLInputElement).value).toBe("reviewer");
    expect((screen.getByLabelText(/temperature/i) as HTMLInputElement).value).toBe("0.7");
    expect((screen.getByLabelText(/max tokens/i) as HTMLInputElement).value).toBe("2048");
    expect(screen.getByText("grep")).toBeInTheDocument();
    expect(screen.getByText("glob")).toBeInTheDocument();
  });

  it("submits a CLI-agent binding as params.agent_profile_id with providerId null", async () => {
    const created = role({ id: "r3", name: "scribe", params: { agent_profile_id: "agent-1" } });
    const upsertRole = vi.fn().mockResolvedValue(ok(created));
    injectIpcCommands({
      listProviders: vi.fn().mockResolvedValue(ok([provider()])),
      listAgentProfiles: vi.fn().mockResolvedValue(ok([profile()])),
      upsertRole,
    } as never);
    renderWithProviders(
      <RoleBindingPanel presetBinding={{ mode: "cli", agentProfileId: "agent-1" }} onClose={vi.fn()} />,
    );

    fireEvent.change(await screen.findByLabelText(/^name$/i), { target: { value: "scribe" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() =>
      expect(upsertRole).toHaveBeenCalledWith(
        expect.objectContaining({
          name: "scribe",
          providerId: null,
          providerIds: [],
          params: { agent_profile_id: "agent-1", model_id: null, memory: null },
        }),
      ),
    );
  });


  it("edits a legacy providerIds-only role without unbinding and preserves extra candidates", async () => {
    const existing = role({
      id: "r4",
      name: "legacy",
      providerId: null,
      providerIds: ["prov-1", "prov-2"],
    });
    const upsertRole = vi.fn().mockResolvedValue(ok(existing));
    injectIpcCommands({
      listProviders: vi.fn().mockResolvedValue(
        ok([
          provider(),
          provider({ id: "prov-2", name: "gpt-backup" }),
        ]),
      ),
      listAgentProfiles: vi.fn().mockResolvedValue(ok([profile()])),
      upsertRole,
    } as never);
    renderWithProviders(<RoleBindingPanel initialRole={existing} onClose={vi.fn()} />);

    // Provider mode is inferred from providerIds even though providerId is null.
    await screen.findByLabelText(/^name$/i);
    fireEvent.change(screen.getByLabelText(/temperature/i), { target: { value: "0.2" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() =>
      expect(upsertRole).toHaveBeenCalledWith(
        expect.objectContaining({
          name: "legacy",
          providerId: "prov-1",
          providerIds: ["prov-1", "prov-2"],
        }),
      ),
    );
  });
});
