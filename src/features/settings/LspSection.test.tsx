/**
 * LspSection install-button state tests: the button must reflect whether the
 * language server is already in place. A probe-confirmed autodetect or a
 * registered user config (github-release installs register the extracted
 * binary as user config — outside PATH, so redetect never sees it) render as
 * "installed" (disabled); anything else stays installable. Guards the
 * regression where a finished install kept showing "安装" instead of
 * "已安装" because the source label was only computed once.
 */
import { screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { injectIpcCommands } from "../../lib/ipc/client";
import { ok } from "../../lib/ipc/test-double-commands";
import type { LspServerConfigDto } from "../../lib/ipc/client";
import { LspSection } from "./LspSection";

function rustConfig(): LspServerConfigDto {
  return { language: "rust", command: "rust-analyzer", args: [], enabled: true };
}

describe("LspSection — install button state", () => {
  it("shows 已安装 (disabled) when the config is autodetected", async () => {
    injectIpcCommands({
      lspGetConfigs: async () => ok([rustConfig()]),
      lspGetStatuses: async () => ok([{ language: "rust", status: "not_started" }]),
      lspInstallStatus: async () => ok([] as string[]),
      lspConfigSource: async (language: string) => ok({ language, source: "autodetected" }),
    });
    renderWithProviders(<LspSection />);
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
    renderWithProviders(<LspSection />);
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
    renderWithProviders(<LspSection />);
    const btn = await screen.findByRole("button", { name: "安装" });
    expect(btn).toBeEnabled();
  });
});
