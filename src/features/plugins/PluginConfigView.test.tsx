/**
 * PluginConfigView tests (ADR-0036 §5/§3): the view must unwrap the
 * `{schema}` / `{config}` NPP envelopes, prefill current values, and submit
 * through `config/set`.
 */
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { injectIpcCommands, resetIpcCommands } from "../../lib/ipc/client";
import { i18n } from "../../i18n";
import { useUiStore } from "../../lib/store/uiStore";
import type { IpcError, JsonValue, Result } from "../../lib/ipc/bindings.gen";
import { PluginConfigView } from "./PluginConfigView";

const schema = {
  type: "object",
  properties: {
    name: { type: "string", title: "Name", default: "bob" },
    port: { type: "integer", title: "Port", default: 8080 },
  },
};

beforeEach(async () => {
  await i18n.changeLanguage("en");
  resetIpcCommands();
  useUiStore.setState({ pluginConfigId: "upper" });
});

describe("PluginConfigView", () => {
  it("unwraps the schema/config envelopes and prefills values", async () => {
    injectIpcCommands({
      pluginConfigCall: async (_pluginId: string, method: string) => {
        if (method === "config/schema") {
          return { status: "ok", data: { schema } };
        }
        if (method === "config/get") {
          return { status: "ok", data: { config: { name: "alice" } } };
        }
        return { status: "ok", data: {} };
      },
    });

    renderWithProviders(<PluginConfigView />);

    expect(await screen.findByLabelText("Name")).toHaveValue("alice");
    expect(screen.getByLabelText("Port")).toHaveValue(8080);
  });

  it("submits materialised values through config/set", async () => {
    const call = vi.fn(
      async (_pluginId: string, method: string): Promise<Result<JsonValue, IpcError>> => {
        if (method === "config/schema") return { status: "ok", data: { schema } };
        if (method === "config/get") return { status: "ok", data: { config: { name: "alice" } } };
        return { status: "ok", data: { ok: true } };
      },
    );
    injectIpcCommands({ pluginConfigCall: call });

    renderWithProviders(<PluginConfigView />);
    await screen.findByLabelText("Name");

    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "carol" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => {
      expect(call).toHaveBeenCalledWith("upper", "config/set", {
        config: { name: "carol", port: 8080 },
      });
    });
  });

  it("shows a load error when the schema call fails", async () => {
    injectIpcCommands({
      pluginConfigCall: async () => ({
        status: "error",
        error: { generic: { code: "plugin_not_loaded", message: "no live plugin process" } },
      }),
    });

    renderWithProviders(<PluginConfigView />);

    expect(await screen.findByText(/Failed to load config/)).toBeInTheDocument();
  });
});
