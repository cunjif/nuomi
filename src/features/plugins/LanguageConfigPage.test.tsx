/**
 * LanguageConfigPage tests: the redesigned per-language page groups runtime,
 * build types and the LSP server into cards; edits save through the same
 * config/set contract and the LSP card is present for LSP-managed languages.
 */
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { injectIpcCommands } from "../../lib/ipc/client";
import { ok } from "../../lib/ipc/test-double-commands";
import { i18n } from "../../i18n";
import { LanguageConfigPage } from "./LanguageConfigPage";

function injectLanguageIpc(callLog: Array<{ id: string; method: string; params: unknown }>): void {
  injectIpcCommands({
    sdkListBuilds: async () =>
      ok([
        {
          id: "node",
          label: "Node.js",
          manifestFile: "package.json",
          command: "npm run build",
          enabled: true,
          outputDir: "dist",
          source: "builtin" as const,
        },
      ]),
    pluginConfigCall: async (id: string, method: string, params: unknown) => {
      callLog.push({ id, method, params });
      if (method === "config/get") {
        return ok({
          config: {
            command: "python",
            args: "",
            enabled: true,
            preRunCommand: "",
            workingDir: "",
            envVars: ["PYTHONUNBUFFERED=1"],
            builds: {
              node: {
                manifestFile: "package.json",
                command: "npm run build",
                enabled: true,
                outputDir: "dist",
              },
            },
          },
        });
      }
      return ok({ ok: true });
    },
    lspGetConfigs: async () =>
      ok([
        {
          language: "javascript",
          command: "typescript-language-server",
          args: ["--stdio"],
          enabled: true,
        },
      ]),
    lspGetStatuses: async () => ok([{ language: "javascript", status: "not_started" }]),
    lspInstallStatus: async () => ok([] as string[]),
    lspConfigSource: async (language: string) => ok({ language, source: "default" }),
  });
}

beforeEach(async () => {
  await i18n.changeLanguage("en");
});

describe("LanguageConfigPage", () => {
  it("groups runtime, builds and LSP into cards and saves through config/set", async () => {
    const calls: Array<{ id: string; method: string; params: unknown }> = [];
    injectLanguageIpc(calls);

    renderWithProviders(<LanguageConfigPage language="javascript" />);

    // Section cards: runtime + builds + LSP (the language server card).
    expect(await screen.findByText("Runtime")).toBeInTheDocument();
    expect(screen.getByText("Project builds")).toBeInTheDocument();
    expect(await screen.findByText(/Language Servers \(LSP\)/)).toBeInTheDocument();
    expect(screen.getByText("Node.js")).toBeInTheDocument();

    // Runtime essentials are visible; advanced fields are collapsed.
    // Role query: the LSP card also renders a "Command" label, but its
    // accessible name is prefixed, so only the runtime field matches.
    expect(screen.getByRole("textbox", { name: "Command" })).toHaveValue("python");
    expect(screen.queryByText("Environment variables")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /advanced/i }));
    expect(screen.getByText("Environment variables")).toBeInTheDocument();
    expect(screen.getByLabelText("Environment variables-key-1")).toHaveValue(
      "PYTHONUNBUFFERED",
    );

    // Editing marks dirty; saving posts the full runtime + builds payload.
    fireEvent.change(screen.getByRole("textbox", { name: "Command" }), {
      target: { value: "python3" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save changes" }));
    await waitFor(() => {
      const setCall = calls.find((c) => c.method === "config/set");
      expect(setCall).toBeDefined();
      const cfg = (setCall?.params as { config: Record<string, unknown> }).config;
      expect(cfg.command).toBe("python3");
      const buildsCfg = cfg.builds as Record<string, { command: string }>;
      expect(buildsCfg.node?.command).toBe("npm run build");
      expect(cfg.envVars).toEqual(["PYTHONUNBUFFERED=1"]);
    });
  });
});
