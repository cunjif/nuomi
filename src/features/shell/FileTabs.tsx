import type { ReactNode } from "react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../../components/ui/Icon/Icon";
import { useUiStore } from "../../lib/store/uiStore";

/**
 * Open-file tab strip: workspace files + temp/library viewer tabs (external
 * SDK sources and editable temp files). Library tabs open as their own tab
 * (a workspace jump never replaces them); nested library jumps rewrite the
 * active library tab in place, so Alt+←/→ walks that chain. Dirty editable
 * temp files and workspace files close via a two-step confirm.
 */
export function FileTabs({ workspaceId }: { workspaceId: string }): ReactNode {
  const { t } = useTranslation();
  const openFiles = useUiStore((s) => s.editorByWorkspace[workspaceId]?.openFiles ?? []);
  const activeFile = useUiStore((s) => s.editorByWorkspace[workspaceId]?.activeFile ?? null);
  const dirtyPaths = useUiStore((s) => s.editorByWorkspace[workspaceId]?.dirtyPaths ?? {});
  const setActiveFile = useUiStore((s) => s.setActiveFile);
  const closeFile = useUiStore((s) => s.closeFile);
  const tempFileTabs = useUiStore((s) => s.tempFileTabs);
  const activeTempFile = useUiStore((s) => s.activeTempFile);
  const focusTempFileTab = useUiStore((s) => s.focusTempFileTab);
  const closeTempFileTab = useUiStore((s) => s.closeTempFileTab);
  /** path awaiting a second click on × (two-step confirm, keyboard friendly) */
  const [confirmingPath, setConfirmingPath] = useState<string | null>(null);
  const [confirmingTempPath, setConfirmingTempPath] = useState<string | null>(null);

  const requestClose = (path: string): void => {
    if (dirtyPaths[path]) setConfirmingPath(path);
    else closeFile(path, workspaceId);
  };

  const requestCloseTemp = (absPath: string, dirty: boolean): void => {
    if (dirty) setConfirmingTempPath(absPath);
    else closeTempFileTab(absPath);
  };

  const workspaceTabActive = activeTempFile === null;

  return (
    <div role="tablist" aria-label={t("files.treeLabel")} className="flex shrink-0 items-center gap-1 overflow-x-auto border-b border-ink-muted/30 bg-surface px-1 py-1">
      {openFiles.map((path) => {
        const dirty = Boolean(dirtyPaths[path]);
        const selected = workspaceTabActive && activeFile === path;
        return (
          <div
            key={path}
            onKeyDown={(e) => {
              if (e.key === "Escape") setConfirmingPath(null);
            }}
            className={`flex shrink-0 items-center rounded text-xs ${
              selected ? "bg-surface-overlay text-ink" : "text-ink-muted hover:bg-surface-overlay"
            }`}
          >
            <button
              type="button"
              role="tab"
              aria-selected={selected}
              onClick={() => setActiveFile(path, workspaceId)}
              title={dirty ? `${path} · ${t("tab.unsavedTitle")}` : path}
              className="flex max-w-40 items-center gap-1 truncate px-2 py-1 focus-visible:ring-2 focus-visible:ring-ink-accent"
            >
              <span className="truncate">
                {path.startsWith("product:") ? path.split(":").slice(2).join(":") : path}
              </span>
              {dirty && <span aria-hidden="true" className="h-1.5 w-1.5 shrink-0 rounded-full bg-state-warn" />}
            </button>
            {confirmingPath === path ? (
              <>
                <button
                  type="button"
                  onClick={() => {
                    setConfirmingPath(null);
                    closeFile(path, workspaceId);
                  }}
                  aria-label={`${t("tab.closeConfirm")} ${path}`}
                  className="px-1 py-1 text-xs text-state-danger hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  {t("tab.closeConfirm")}
                </button>
                <button
                  type="button"
                  onClick={() => setConfirmingPath(null)}
                  aria-label={`${t("common.cancel")} ${path}`}
                  className="px-1 py-1 text-xs text-ink-muted hover:text-ink focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  {t("common.cancel")}
                </button>
              </>
            ) : (
              <button
                type="button"
                onClick={() => requestClose(path)}
                aria-label={`${t("common.close")} ${path}`}
                className="px-1 py-1 text-ink-muted hover:text-state-danger focus-visible:ring-2 focus-visible:ring-ink-accent"
              >
                <Icon name="close" size={12} />
              </button>
            )}
          </div>
        );
      })}
      {tempFileTabs.map((entry) => {
        const selected = activeTempFile === entry.absPath;
        const dirty = entry.dirty && entry.readOnly !== true;
        return (
          <div
            key={`temp:${entry.absPath}`}
            onKeyDown={(e) => {
              if (e.key === "Escape") setConfirmingTempPath(null);
            }}
            className={`flex shrink-0 items-center rounded text-xs ${
              selected ? "bg-surface-overlay text-ink" : "text-ink-muted hover:bg-surface-overlay"
            }`}
          >
            <button
              type="button"
              role="tab"
              aria-selected={selected}
              onClick={() => focusTempFileTab(entry.absPath)}
              title={entry.absPath}
              className="flex max-w-52 items-center gap-1 truncate px-2 py-1 focus-visible:ring-2 focus-visible:ring-ink-accent"
            >
              <span className="shrink-0 rounded bg-ink-muted/15 px-1 text-[10px] uppercase text-ink-muted">
                {entry.library === true ? t("editor.externalLibraryBadge") : t("chat.sources.tempFile")}
              </span>
              <span className="truncate">{entry.name}</span>
              {dirty && <span aria-hidden="true" className="h-1.5 w-1.5 shrink-0 rounded-full bg-state-warn" />}
            </button>
            {confirmingTempPath === entry.absPath ? (
              <>
                <button
                  type="button"
                  onClick={() => {
                    setConfirmingTempPath(null);
                    closeTempFileTab(entry.absPath);
                  }}
                  aria-label={`${t("tab.closeConfirm")} ${entry.name}`}
                  className="px-1 py-1 text-xs text-state-danger hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  {t("tab.closeConfirm")}
                </button>
                <button
                  type="button"
                  onClick={() => setConfirmingTempPath(null)}
                  aria-label={`${t("common.cancel")} ${entry.name}`}
                  className="px-1 py-1 text-xs text-ink-muted hover:text-ink focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  {t("common.cancel")}
                </button>
              </>
            ) : (
              <button
                type="button"
                onClick={() => requestCloseTemp(entry.absPath, dirty)}
                aria-label={`${t("common.close")} ${entry.name}`}
                className="px-1 py-1 text-ink-muted hover:text-state-danger focus-visible:ring-2 focus-visible:ring-ink-accent"
              >
                <Icon name="close" size={12} />
              </button>
            )}
          </div>
        );
      })}
    </div>
  );
}
