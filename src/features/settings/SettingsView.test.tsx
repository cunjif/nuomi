/**
 * SettingsView tab bar tests: sections switch through the top nav instead of
 * stacking on one long page (and only the active section mounts).
 */
import { fireEvent, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { i18n } from "../../i18n";
import { SettingsView } from "./SettingsView";

beforeEach(async () => {
  await i18n.changeLanguage("en");
});

describe("SettingsView — top tab navigation", () => {
  it("renders the section tabs and mounts only the active panel", async () => {
    renderWithProviders(<SettingsView />);

    const tablist = await screen.findByRole("tablist", { name: /settings sections/i });
    expect(tablist).toBeInTheDocument();
    // Default tab: Providers — the provider list panel is visible.
    expect(await screen.findByRole("button", { name: /\+ add provider/i })).toBeInTheDocument();

    // Switch to Roles: the Roles panel replaces the provider list.
    fireEvent.click(screen.getByRole("tab", { name: /^Roles$/ }));
    expect(await screen.findByRole("heading", { name: "Roles" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /\+ add provider/i })).toBeNull();

    // Evolution tab hosts the four-dimension evolution settings panel.
    fireEvent.click(screen.getByRole("tab", { name: /^Evolution$/ }));
    expect(await screen.findByRole("heading", { name: /^Evolution$/ })).toBeInTheDocument();
  });

  it("hosts no workspace tab — the multi-workspace panel retired with ADR-0021", async () => {
    renderWithProviders(<SettingsView />);

    const tabs = await screen.findAllByRole("tab");
    // 8 tabs: the SDK tab retired with ADR-0037 and the LSP tab retired next —
    // both moved onto the per-language plugin config pages.
    expect(tabs.length).toBe(8);
    expect(screen.queryByRole("tab", { name: /workspace/i })).toBeNull();
    expect(screen.queryByRole("tab", { name: /^SDK$/i })).toBeNull();
    expect(screen.queryByRole("tab", { name: /^LSP$/i })).toBeNull();
  });
});
