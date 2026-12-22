import type { ReactNode } from "react";
import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery } from "@tanstack/react-query";
import { ipc } from "../../lib/ipc/client";
import { useOpenWorkspace } from "../../lib/store/workspaceQueries";
import {
  activateBuiltinEditorExtensions,
  getOverlays,
  getToolbarActions,
  isEditorExtensionEnabled,
  useEditorExtVersion,
} from "../../lib/editor-ext";
import { ExtensionsPanel } from "../../lib/editor-ext/ExtensionsPanel";
import { FileTabs } from "./FileTabs";
import { FileTree } from "./FileTree";
import { MonacoTab } from "./MonacoTab";
import { TempFileTab } from "./TempFileTab";
import { EditableTempFileTab } from "./temp-workspace/EditableTempFileTab";
import { languageForPath } from "./editorLanguage";
import { isLspLanguage, useLanguageRegistryVersion } from "../../lib/lsp-languages";
import { WorkspaceBottomBar } from "./WorkspaceBottomBar";
import { WorkspaceListDialog } from "./WorkspaceListDialog";
import { RunEntryButtons } from "./run/RunEntryButtons";
import { RunStatusBar } from "./run/RunStatusBar";
import { RightPanelDock } from "./RightPanelDock";
import { RightFloatToolbar } from "./right-toolbar/RightFloatToolbar";
import { EditorSelectionHost } from "../editor-selection/EditorSelectionHost";
import { Icon } from "../../components/ui/Icon/Icon";
import { PanelResizer } from "../../components/ui/PanelResizer";
import {
  useUiStore,
  PANEL_MIN_WIDTH,
  PANEL_MAX_WIDTH,
  PANEL_DEFAULT_WIDTH,
} from "../../lib/store/uiStore";

// Register + contribute the builtin editor extensions once at module load so
// preview matchers are queryable during the first child (MonacoTab) render.
// Idempotent: registerEditorExtension dedupes by id.
activateBuiltinEditorExtensions();

/**
 * Sidebar-hosted workspace toolbar (用户截图布局): the actions that used to
 * share the top nav strip now live at the top of the explorer sidebar —
 * every toolbar action contributed by editor extensions (注释 / 扩展 …),
 * with the workspace row below doubling as the switch-workspace trigger.
 */
export function EditorToolbar(): ReactNode {
  const { t } = useTranslation();
  const workspaceQuery = useQuery({ queryKey: ["workspace"], queryFn: ipc.getWorkspace });
  const { data: openWorkspace } = useOpenWorkspace();
  const [switchOpen, setSwitchOpen] = useState(false);
  const root = workspaceQuery.data?.root ?? "";
  const displayName = openWorkspace?.name ?? openWorkspace?.label ?? openWorkspace?.labelFull ?? root;
  // Subscribe so contributed toolbar actions appear/disappear live when an
  // extension is toggled in the manager panel.
  useEditorExtVersion();

  return (
    <div className="shrink-0 border-b border-ink-muted/30 bg-surface">
      <div className="flex items-center gap-1 p-1.5">
        {getToolbarActions().map(({ action }) => (
          <action.Component key={action.id} />
        ))}
        {isEditorExtensionEnabled("workbench.runPanel") && <RunEntryButtons />}
        <ExtensionsPanel />
      </div>
      {/* 工作区标题行整行即切换入口（打开 WorkspaceListDialog）——原独立
      「切换工作区」按钮已并入此行（原型 prototypes/workspace-header-switch）。 */}
      <button
        type="button"
        onClick={() => setSwitchOpen(true)}
        aria-label={t("workspace.switchWorkspace")}
        aria-haspopup="dialog"
        aria-expanded={switchOpen}
        className="flex w-full items-center gap-1 border-t border-ink-muted/30 px-2 py-1 text-left text-xs text-ink-muted transition-colors hover:bg-surface-overlay hover:text-ink focus-visible:ring-2 focus-visible:ring-ink-accent"
      >
        <span className="shrink-0 font-semibold uppercase tracking-wide text-ink-muted">{t("workspace.current")}</span>
        <span className="min-w-0 flex-1 truncate font-mono" title={displayName}>
          {displayName}
        </span>
        <Icon name="chevron-down" size={12} className="shrink-0 opacity-75" />
      </button>
      <WorkspaceListDialog open={switchOpen} onClose={() => setSwitchOpen(false)} />
    </div>
  );
}

/**
 * Full-area workspace editor (nav rework, 需求 5), laid out following the
 * VSCode editor model (用户截图为准确布局):
 *
 *   ┌──────────────────────────────┬──────────────┐
 *   │ breadcrumb row + 保存(Ctrl+S) │ open tabs    │
 *   │ Monaco (own scroll)          │ 工作区文件    │
 *   │ status row                   │ tree (scroll)│
 *   └──────────────────────────────┴──────────────┘
 *
 * Explorer sidebar sits on the right of the editor column; the two panels
 * scroll independently. Scroll discipline (VSCode 设计理念): the page never
 * scrolls — every panel owns exactly one scroll container and every flex
 * ancestor carries min-h-0 so the inner heights are definite.
 */
export function EditorArea({ workspaceId }: { workspaceId: string }): ReactNode {
  const { t } = useTranslation();
  const openFiles = useUiStore((s) => s.editorByWorkspace[workspaceId]?.openFiles ?? []);
  const activeFile = useUiStore((s) => s.editorByWorkspace[workspaceId]?.activeFile ?? null);
  // chat_rich_bind spec 5.2.1-6: the one-shot external-file temp tab takes
  // over the editor column while it is open (memory-only, destroyed on
  // workspace switch).
  const tempFileTab = useUiStore((s) => s.tempFileTab);
  const tempFileTabs = useUiStore((s) => s.tempFileTabs);
  const activeTempFile = useUiStore((s) => s.activeTempFile);
  const activeTempEntry =
    activeTempFile !== null ? tempFileTabs.find((t) => t.absPath === activeTempFile) ?? null : null;
  // Re-render when feature toggles change (workbench.runPanel etc.).
  useEditorExtVersion();
  // Re-render when the SDK language snapshot changes the extension map / LSP set.
  useLanguageRegistryVersion();
  // Explorer sidebar layout (width / collapsed dock / fully hidden), shared
  // via uiStore.rightPanel and persisted to localStorage.
  const rightPanel = useUiStore((s) => s.rightPanel);
  const setRightPanel = useUiStore((s) => s.setRightPanel);
  const editorColumnRef = useRef<HTMLDivElement | null>(null);

  return (
    <section aria-label={t("files.treeLabel")} className="flex h-full min-h-0 flex-1 flex-col bg-surface-raised">
      {/* Open-file tab strip: directly below the 对话|文件编辑 nav row
      (用户布局), spanning the editor panel. */}
      {(openFiles.length > 0 || tempFileTabs.length > 0) && <FileTabs workspaceId={workspaceId} />}
      <div className="flex min-h-0 flex-1">
        {/* Editor column: Monaco header/body/status live inside MonacoTab;
        the column itself never scrolls (Monaco owns its own viewport).
        Overlays (extension floating panels) anchor here. */}
        <div ref={editorColumnRef} className="relative flex min-h-0 min-w-0 flex-1 flex-col">
          <EditorSelectionHost workspaceId={workspaceId} editorColumnRef={editorColumnRef}>
            {activeTempEntry !== null ? (
              <EditableTempFileTab
                key={`${activeTempEntry.absPath}:${activeTempEntry.language ?? languageForPath(activeTempEntry.name)}:${isLspLanguage(activeTempEntry.language ?? languageForPath(activeTempEntry.name)) ? "lsp" : "plain"}`}
                entry={activeTempEntry}
              />
            ) : tempFileTab !== null ? (
              <TempFileTab />
            ) : activeFile !== null && openFiles.includes(activeFile) ? (
              <MonacoTab
                key={`${workspaceId}:${activeFile}:${languageForPath(activeFile)}:${isLspLanguage(languageForPath(activeFile)) ? "lsp" : "plain"}`}
                path={activeFile}
                workspaceId={workspaceId}
              />
            ) : (
              <div className="flex min-h-0 flex-1 items-center justify-center p-6 text-sm text-ink-muted">
                {t("editor.openFileHint")}
              </div>
            )}
          </EditorSelectionHost>
          {getOverlays().map(({ overlay }) => (
            <overlay.Component key={overlay.id} />
          ))}
          {isEditorExtensionEnabled("workbench.runPanel") && <RunStatusBar />}
          <RightFloatToolbar workspaceId={workspaceId} surface="workbench" />
        </div>
        {/* Explorer sidebar (right, per 用户截图): workspace actions + root
        label on top, then ONE scroll container for the whole tree. Hidden
        state renders nothing (restored via AreaNav); collapsed state swaps
        the panel for its icon dock. */}
        {rightPanel.hidden ? null : rightPanel.collapsed ? (
          <RightPanelDock workspaceId={workspaceId} />
        ) : (
          <aside
            aria-label={t("files.treeLabel")}
            style={{ width: rightPanel.width }}
            className="relative flex shrink-0 flex-col border-l border-ink-muted/30 bg-surface"
          >
            <EditorToolbar />
            <div className="min-h-0 flex-1 overflow-y-auto p-2">
              <FileTree workspaceId={workspaceId} />
            </div>
            <WorkspaceBottomBar workspaceId={workspaceId} />
            <PanelResizer
              side="right"
              width={rightPanel.width}
              minWidth={PANEL_MIN_WIDTH}
              maxWidth={PANEL_MAX_WIDTH}
              onWidthChange={(width) => setRightPanel({ width })}
              onCollapse={() => setRightPanel({ collapsed: true })}
              onReset={() => setRightPanel({ width: PANEL_DEFAULT_WIDTH })}
              resizeLabel={t("shell.panelResize")}
              collapseLabel={t("shell.panelCollapseRight")}
            />
          </aside>
        )}
      </div>
    </section>
  );
}
