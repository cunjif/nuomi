/**
 * LspLanguagePanel install-button state tests (ported from the retired
 * Settings LSP section): the button must reflect whether the language server
 * is already in place. A probe-confirmed autodetect or a registered user
 * config (github-release installs register the extracted binary as user
 * config — outside PATH, so redetect never sees it) render as "installed"
 * (disabled); anything else stays installable.
 */
import { screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { injectIpcCommands } from "../../lib/ipc/client";
import { ok } from "../../lib/ipc/test-double-commands";
import type { LspServerConfigDto } from "../../lib/ipc/client";
import { LspLanguagePanel } from "./LspLanguagePanel";

function rustConfig(): LspServerConfigDto {
  return { language: "rust", command: "rust-analyzer", args: [], enabled: true };
}

describe("LspLanguagePanel — install button state", () => {
  it("shows 已安装 (disabled) when the config is autodetected", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig()]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "autodetected" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const btn = await screen.findByRole("button", { name: "已安装" });
    expect(btn).toBeDisabled();
  });

  it("shows 已安装 (disabled) for a user config (github-release install terminal state)", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig()]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "user" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const btn = await screen.findByRole("button", { name: "已安装" });
    expect(btn).toBeDisabled();
  });

  it("shows an enabled 安装 button when nothing is installed (default source)", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig()]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "default" }),
    });
    renderWithProviders(<LspLanguagePanel language="rust" />);
    const btn = await screen.findByRole("button", { name: "安装" });
    expect(btn).toBeEnabled();
  });
});
