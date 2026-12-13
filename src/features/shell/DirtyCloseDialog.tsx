import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Dialog } from "../../components/ui/Dialog";

export interface DirtyCloseDialogProps {
  open: boolean;
  /** Workspace-relative paths (or absolute temp paths) that will be lost. */
  paths: string[];
  /** Optional explicit dialog title (close vs. close others/all). */
  title?: string;
  onConfirm: () => void;
  onCancel: () => void;
}

/** Confirmation shown when a tab close would discard unsaved edits. */
export function DirtyCloseDialog({
  open,
  paths,
  title,
  onConfirm,
  onCancel,
}: DirtyCloseDialogProps): ReactNode {
  const { t } = useTranslation();
  const visible = paths.slice(0, 10);
  const remaining = paths.length - visible.length;

  return (
    <Dialog
      open={open}
      title={title ?? t("tab.dirtyClose.title")}
      onClose={onCancel}
      footer={
        <>
          <button
            type="button"
            onClick={onCancel}
            className="sketch-btn px-3 py-1 text-sm text-ink-muted focus-visible:ring-2 focus-visible:ring-ink-accent"
          >
            {t("tab.dirtyClose.cancel")}
          </button>
          <button
            type="button"
            onClick={onConfirm}
            className="sketch-btn px-3 py-1 text-sm text-state-danger focus-visible:ring-2 focus-visible:ring-ink-accent"
          >
            {t("tab.dirtyClose.confirm")}
          </button>
        </>
      }
    >
      <p className="text-xs text-ink-muted">{t("tab.dirtyClose.body")}</p>
      <div className="mt-2 space-y-0.5">
        {visible.map((p) => (
          <div key={p} className="truncate font-mono text-xs text-ink">
            {p}
          </div>
        ))}
        {remaining > 0 && <div className="text-xs text-ink-muted">… {remaining}</div>}
      </div>
    </Dialog>
  );
}
