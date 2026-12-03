/**
 * LspLanguagePanel server-state tests: "installed" must come from the backend
 * command-resolution probe, not from the config source. A user-authored
 * config can point at a missing binary (the classic failed state), and a
 * github-release install registers an absolute path as user config.
 */
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { injectIpcCommands } from "../../lib/ipc/client";
import { ok } from "../../lib/ipc/test-double-commands";
import type { LspServerConfigDto } from "../../lib/ipc/client";
import { LspLanguagePanel } from "./LspLanguagePanel";

function rustConfig(overrides: Partial<LspServerConfigDto> = {}): LspServerConfigDto {
  return {
    language: "rust",
    command: "rust-analyzer",
    args: [],
    enabled: true,
    server_available: false,
    server_installable: true,
    ...overrides,
  };
}

describe("LspLanguagePanel — install button state", () => {
  it("shows 已安装 (disabled) when the command resolves (autodetected)", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig({ server_available: true })]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "autodetected" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const btn = await screen.findByRole("button", { name: "已安装" });
    expect(btn).toBeDisabled();
  });

  it("shows 已安装 (disabled) for a user config whose command resolves", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig({ server_available: true })]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "user" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const btn = await screen.findByRole("button", { name: "已安装" });
    expect(btn).toBeDisabled();
  });

  it("keeps 安装 enabled for a user config whose command is missing", async () => {
    // Regression: source === "user" used to render 已安装 even though the
    // binary was absent and the status showed failed.
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig({ server_available: false })]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "user" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const btn = await screen.findByRole("button", { name: "安装" });
    expect(btn).toBeEnabled();
  });

  it("disables the button when no installer exists for the language", async () => {
    injectIpcCommands({
      lspGetConfigs: async () =>
        ok([rustConfig({ server_available: false, server_installable: false })]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "user" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const btn = await screen.findByRole("button", { name: "无法自动安装" });
    expect(btn).toBeDisabled();
  });
});

describe("LspLanguagePanel — disabled means stopped", () => {
  it("turns the running control into a grayed-out Start when disabled", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig({ server_available: true, enabled: true })]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "ready" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "user" }),
      lspSetConfig: async () => ok(null),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);

    const toggle = await screen.findByTestId("lsp-enabled-toggle");
    expect(toggle).toHaveTextContent("已启用");
    expect(screen.getByRole("button", { name: "停止" })).toBeEnabled();

    fireEvent.click(toggle);

    await waitFor(() => expect(toggle).toHaveTextContent("已停用"));
    // Backend stop is part of set_config; the panel collapses the running
    // Stop control into a disabled Start immediately.
    const start = screen.getByRole("button", { name: "启动" });
    expect(start).toBeDisabled();
    expect(screen.queryByRole("button", { name: "停止" })).toBeNull();
  });
});

describe("LspLanguagePanel — enabled vs failed", () => {
  it("labels an enabled-but-failed server explicitly and shows the reason", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig({ server_available: false })]),
      lspGetStatuses: async () =>
        ok([{ language: "rust", status: "failed: rust-analyzer: not found" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "user" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const toggle = await screen.findByTestId("lsp-enabled-toggle");
    expect(toggle).toHaveTextContent("已启用 · 启动失败");
    expect(toggle).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("lsp-failure-reason")).toHaveTextContent("rust-analyzer: not found");
  });

  it("keeps the plain 已启用 label while the server is merely not started", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig({ server_available: true })]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "autodetected" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const toggle = await screen.findByTestId("lsp-enabled-toggle");
    expect(toggle).toHaveTextContent("已启用");
    expect(toggle).not.toHaveTextContent("启动失败");
    expect(screen.queryByTestId("lsp-failure-reason")).toBeNull();
  });
});