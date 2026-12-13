import type { ContextMenuItem } from "../../../components/ui/ContextMenu";

export interface TabMenuConfig {
  t: (key: string) => string;
  /** Workspace-relative path, or the absolute path for a temp tab. */
  path: string;
  dirty: boolean;
  isTemp: boolean;
  absolutePath: string;
  onClose: () => void;
  onCloseOthers: () => void;
  onCloseAll: () => void;
  onCopyPath: (absolute: boolean) => void;
  onReveal: () => void;
}

/** VS Code-like tab context menu (shared by workspace + temp tabs). */
export function buildTabMenu(config: TabMenuConfig): ContextMenuItem[] {
  const { t, isTemp } = config;
  const items: ContextMenuItem[] = [
    {
      type: "item",
      id: "close",
      label: t("tab.menu.close"),
      shortcut: "Ctrl+W",
      danger: config.dirty,
      onSelect: config.onClose,
    },
  ];

  if (!isTemp) {
    items.push(
      {
        type: "item",
        id: "closeOthers",
        label: t("tab.menu.closeOthers"),
        onSelect: config.onCloseOthers,
      },
      {
        type: "item",
        id: "closeAll",
        label: t("tab.menu.closeAll"),
        onSelect: config.onCloseAll,
      },
    );
  }

  items.push({ type: "separator" });
  items.push({
    type: "item",
    id: "copyPath",
    label: t("tab.menu.copyPath"),
    onSelect: () => config.onCopyPath(true),
  });
  if (!isTemp) {
    items.push({
      type: "item",
      id: "copyRelativePath",
      label: t("tab.menu.copyRelativePath"),
      onSelect: () => config.onCopyPath(false),
    });
  }

  if (!isTemp) {
    items.push(
      { type: "separator" },
      {
        type: "item",
        id: "revealInTree",
        label: t("tab.menu.revealInTree"),
        onSelect: config.onReveal,
      },
    );
  }

  return items;
}
