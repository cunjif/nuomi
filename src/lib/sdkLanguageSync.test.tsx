/**
 * Boot bridge: a sdkListConfigs snapshot must reach the runtime language
 * registry (extension map + LSP set). This is the wiring that was missing
 * after ADR-0037 pluginized language support.
 */
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { renderHook, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { injectIpcCommands, resetIpcCommands } from "./ipc/client";
import { testDoubleCommands } from "./ipc/test-double";
import type { SdkEntryDto } from "./ipc/bindings.gen";
import { isLspLanguage, languageForExtension, resetLanguageRegistryForTest } from "./languageRegistry";
import { useSdkLanguageSync } from "./sdkLanguageSync";

const ELIXIR: SdkEntryDto = {
  language: "elixir",
  label: "Elixir",
  fileExtensions: [".ex", ".exs"],
  runtime: null,
  build: null,
  lsp: {
    serverCommand: "elixir-ls",
    serverArgs: [],
    installSource: null,
    installRepo: null,
    installPackage: null,
    assetGlob: null,
    requiresRuntime: null,
  },
  source: "builtin",
};

function makeWrapper(): ({ children }: { children: ReactNode }) => ReactNode {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return ({ children }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>;
}

describe("useSdkLanguageSync — SDK snapshot → language registry", () => {
  beforeEach(() => {
    resetLanguageRegistryForTest();
  });

  afterEach(() => {
    resetLanguageRegistryForTest();
    resetIpcCommands();
  });

  it("maps plugin extensions and enables LSP for the declared language", async () => {
    const base = testDoubleCommands();
    injectIpcCommands({
      ...base,
      sdkListConfigs: async () => ({ status: "ok" as const, data: [ELIXIR] }),
    });

    renderHook(() => useSdkLanguageSync(true), { wrapper: makeWrapper() });

    await waitFor(() => {
      expect(languageForExtension("ex")).toBe("elixir");
      expect(isLspLanguage("elixir")).toBe(true);
    });
    expect(languageForExtension("exs")).toBe("elixir");
  });

  it("does nothing while disabled", async () => {
    const base = testDoubleCommands();
    injectIpcCommands({
      ...base,
      sdkListConfigs: async () => ({ status: "ok" as const, data: [ELIXIR] }),
    });

    renderHook(() => useSdkLanguageSync(false), { wrapper: makeWrapper() });
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(languageForExtension("ex")).toBeNull();
  });
});
