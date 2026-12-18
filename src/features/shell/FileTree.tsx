import type { ReactNode } from "react";
import {
  createContext,
  useContext,
  useEffect,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { open as pickFolder } from "@tauri-apps/plugin-dialog";
import { ipc } from "../../lib/ipc/client";
import { describeError } from "../../i18n";
import { treeBucketKey, useUiStore } from "../../lib/store/uiStore";
import { createAndAddTerminal } from "../terminal/createTerminal";
import { useOpenWorkspace } from "../../lib/store/workspaceQueries";
import { ContextMenu, type ContextMenuItem } from "../../components/ui/ContextMenu";
import { languageForPath } from "./editorLanguage";
import { languageToRunCommand, detectBuildCommand } from "./run/languageToRuntime";
import { SDK_CONFIGS_KEY, parseSdkConfigs } from "./run/sdkConfigs";
import { DeleteConfirmDialog } from "./DeleteConfirmDialog";
import {
  batchDelete,
  batchCopyInto,
  batchMoveInto,
  joinPath,
  parentOf,
  useCreateFile,
  useCreateDir,
  useRename,
} from "./fileOps";

const ILLEGAL_NAME_CHARS = /[/\\:*?"<>|]/;

interface NodeContext {
  workspaceId: string;
  /** P2-N expansion bucket key (`<workspaceId>::<focusedDirId>`); null when
   *  no focused work directory exists (tree is empty/disabled then). */
  treeBucketKey: string | null;
  /** P2-N: toggles one expanded path within the context's bucket (no-op when
   *  the bucket key is null). */
  toggleTreeDir: (path: string) => void;
  selectedPaths: string[];
  renaming: string | null;
  creating: { parent: string; isDir: boolean } | null;
  onNodeClick: (e: React.MouseEvent, path: string, isDir: boolean) => void;
  onNodeContextMenu: (e: React.MouseEvent, path: string, isDir: boolean) => void;
  onRenameSubmit: (from: string, to: string) => void;
  onRenameCancel: () => void;
  onCreateSubmit: (parent: string, name: string, isDir: boolean) => void;
  onCreateCancel: () => void;
}

const NodeCtx = createContext<NodeContext | null>(null);

function useNodeCtx(): NodeContext {
  const ctx = useContext(NodeCtx);
  if (!ctx) throw new Error("FileTree node used outside FileTree");
  return ctx;
}

export function FileTree({ workspaceId }: { workspaceId: string }): ReactNode {
  const { t } = useTranslation();
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const qc = useQueryClient();
  const { data: openWorkspace } = useOpenWorkspace();
  const hasDirectories = (openWorkspace?.directories ?? []).some((d) => d.mounted);
  // P2-N: the FileTree root lists the focused (isActive) work directory —
  // bucket expansion by that directory's stable id so switching focus
  // directories or workspaces swaps buckets instead of resetting.
  const focusedDirId = (openWorkspace?.directories ?? []).find((d) => d.isActive)?.id ?? null;
  const bucketKey = focusedDirId !== null ? treeBucketKey(workspaceId, focusedDirId) : null;
  // P2-N: one-shot hydration of the persisted expansion blob. Both hosts
  // (workbench sidebar / terminal area) share the same store buckets.
  useEffect(() => {
    void useUiStore.getState().hydrateTreeExpanded();
  }, []);
  const revealRequest = useUiStore((s) => s.revealRequest);
  // Editor context-menu "Reveal in Explorer": expand every ancestor first,
  // then select/scroll once the lazily queried directory rows have rendered.
  useEffect(() => {
    if (revealRequest === null || revealRequest.workspaceId !== workspaceId || bucketKey === null) return;
    const path = revealRequest.path;
    const parts = path.split("/");
    const ancestors = parts.slice(0, -1).map((_, index) => parts.slice(0, index + 1).join("/"));
    useUiStore.getState().expandTreePaths(bucketKey, ancestors);
    useUiStore.getState().setSelectedPaths([path], workspaceId);
    let attempts = 0;
    const timer = setInterval(() => {
      const node = Array.from(document.querySelectorAll<HTMLElement>("[data-path]")).find(
        (el) => el.dataset.path === path,
      );
      if (node !== undefined) {
        if (typeof node.scrollIntoView === "function") node.scrollIntoView({ block: "center" });
        useUiStore.getState().clearRevealRequest();
        clearInterval(timer);
      } else if (attempts >= 10) {
        useUiStore.getState().clearRevealRequest();
        clearInterval(timer);
      }
      attempts += 1;
    }, 100);
    return () => clearInterval(timer);
  }, [revealRequest, workspaceId, bucketKey]);
  const rootQuery = useQuery({ queryKey: ["dir", workspaceId, ""], queryFn: () => ipc.listDir("", workspaceId), enabled: hasDirectories });
  const sdkQuery = useQuery({ queryKey: ["app-setting", SDK_CONFIGS_KEY], queryFn: () => ipc.appSettingGet(SDK_CONFIGS_KEY) });

  const handleAddDir = async (): Promise<void> => {
    const selected = await pickFolder({ directory: true, multiple: false });
    if (!selected) return;
    await useUiStore.getState().openDirectory(selected);
    void qc.invalidateQueries({ queryKey: ["workspace"] });
  };

  const selectedPaths = useUiStore((s) => s.editorByWorkspace[workspaceId]?.selectedPaths ?? []);
  const lastSelectedPath = useUiStore((s) => s.editorByWorkspace[workspaceId]?.lastSelectedPath ?? null);
  const setSelectedPaths = useUiStore((s) => s.setSelectedPaths);
  const toggleSelected = useUiStore((s) => s.toggleSelected);
  const selectRange = useUiStore((s) => s.selectRange);
  const clearSelection = useUiStore((s) => s.clearSelection);
  const clipboardPaths = useUiStore((s) => s.editorByWorkspace[workspaceId]?.clipboardPaths ?? []);
  const clipboardMode = useUiStore((s) => s.editorByWorkspace[workspaceId]?.clipboardMode ?? null);
  const setClipboard = useUiStore((s) => s.setClipboard);
  const clearClipboard = useUiStore((s) => s.clearClipboard);
  const openFile = useUiStore((s) => s.openFile);

  const createFileMut = useCreateFile();
  const createDirMut = useCreateDir();
  const renameMut = useRename();

  const setActiveArea = useUiStore((s) => s.setActiveArea);

  function createRunTerminal(cmd: string, title: string): void {
    if (workspaceId === null) return;
    // Omitted dirId binds to the terminal bucket's active directory after
    // hydration (falling back to the workspace default).
    void createAndAddTerminal({
      workspaceId,
      title,
      initialCommand: cmd,
    }).then(() => {
      if (!mountedRef.current) return;
      const live = useUiStore.getState();
      if (live.activeWorkspaceId !== workspaceId) return;
      if (live.activeArea !== "workbench" && live.activeArea !== "terminal") return;
      setActiveArea("terminal");
    });
  }

  const [menu, setMenu] = useState<{ x: number; y: number; path: string; isDir: boolean } | null>(null);
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [renaming, setRenaming] = useState<string | null>(null);
  const [creating, setCreating] = useState<{ parent: string; isDir: boolean } | null>(null);
  const [error, setError] = useState<string | null>(null);

  function getVisiblePaths(): string[] {
    const el = document.querySelector("[data-filetree-root]");
    if (!el) return [];
    return Array.from(el.querySelectorAll<HTMLElement>("[data-path]"))
      .map((n) => n.dataset.path ?? "")
      .filter(Boolean);
  }

  function handleNodeClick(e: React.MouseEvent, path: string, isDir: boolean): void {
    if (e.ctrlKey || e.metaKey) {
      e.preventDefault();
      toggleSelected(path, workspaceId);
      return;
    }
    if (e.shiftKey && lastSelectedPath) {
      e.preventDefault();
      selectRange(lastSelectedPath, path, getVisiblePaths(), workspaceId);
      return;
    }
    setSelectedPaths([path], workspaceId);
    if (!isDir) openFile(path, workspaceId);
  }

  function handleNodeContextMenu(e: React.MouseEvent, path: string, isDir: boolean): void {
    e.preventDefault();
    if (!selectedPaths.includes(path)) setSelectedPaths([path], workspaceId);
    setMenu({ x: e.clientX, y: e.clientY, path, isDir });
  }

  function onRenameSubmit(from: string, to: string): void {
    if (from === to) {
      setRenaming(null);
      return;
    }
    renameMut.mutate(
      { from, to },
      {
        onSuccess: () => setRenaming(null),
        onError: (err) => {
          setError(describeError(err));
          setRenaming(null);
        },
      },
    );
  }

  function onCreateSubmit(parent: string, name: string, isDir: boolean): void {
    if (!name || ILLEGAL_NAME_CHARS.test(name)) {
      setError(t("files.invalidName"));
      return;
    }
    const path = joinPath(parent, name);
    if (isDir) {
      createDirMut.mutate(path, {
        onSuccess: () => setCreating(null),
        onError: (err) => {
          setError(describeError(err));
          setCreating(null);
        },
      });
    } else {
      createFileMut.mutate(
        { path },
        {
          onSuccess: () => setCreating(null),
          onError: (err) => {
            setError(describeError(err));
            setCreating(null);
          },
        },
      );
    }
  }

  const ctxValue: NodeContext = {
    workspaceId,
    treeBucketKey: bucketKey,
    toggleTreeDir: (path) => {
      if (bucketKey !== null) useUiStore.getState().toggleTreeDir(bucketKey, path);
    },
    selectedPaths,
    renaming,
    creating,
    onNodeClick: handleNodeClick,
    onNodeContextMenu: handleNodeContextMenu,
    onRenameSubmit,
    onRenameCancel: () => setRenaming(null),
    onCreateSubmit,
    onCreateCancel: () => setCreating(null),
  };

  const menuPath = menu?.path ?? "";
  const menuIsDir = menu?.isDir ?? true;
  const menuParent = menuPath === "" ? "" : parentOf(menuPath);
  const targetDir = selectedPaths.length === 1 ? (menuIsDir ? menuPath : menuParent) : "";
  const singleSelected = selectedPaths.length === 1 ? selectedPaths[0] : null;

  function buildMenuItems(): ContextMenuItem[] {
    const items: ContextMenuItem[] = [];
    const canCreate = singleSelected !== null;
    const canPaste = singleSelected !== null && clipboardPaths.length > 0;
    items.push({
      type: "item",
      id: "newFile",
      label: t("files.newFile"),
      icon: "plus",
      disabled: !canCreate,
      onSelect: () => setCreating({ parent: targetDir, isDir: false }),
    });
    items.push({
      type: "item",
      id: "newFolder",
      label: t("files.newFolder"),
      icon: "plus",
      disabled: !canCreate,
      onSelect: () => setCreating({ parent: targetDir, isDir: true }),
    });
    items.push({ type: "separator" });
    items.push({
      type: "item",
      id: "rename",
      label: t("files.rename"),
      disabled: singleSelected === null,
      onSelect: () => singleSelected && setRenaming(singleSelected),
    });
    items.push({
      type: "item",
      id: "delete",
      label: t("files.delete"),
      icon: "trash",
      danger: true,
      disabled: selectedPaths.length === 0,
      onSelect: () => {
        if (selectedPaths.length > 0) setDeleteOpen(true);
      },
    });
    items.push({ type: "separator" });
    items.push({
      type: "item",
      id: "copy",
      label: t("files.copy"),
      icon: "copy",
      disabled: selectedPaths.length === 0,
      onSelect: () => setClipboard(selectedPaths, "copy", workspaceId),
    });
    items.push({
      type: "item",
      id: "cut",
      label: t("files.cut"),
      disabled: selectedPaths.length === 0,
      onSelect: () => setClipboard(selectedPaths, "cut", workspaceId),
    });
    items.push({
      type: "item",
      id: "paste",
      label: t("files.paste"),
      disabled: !canPaste,
      onSelect: async () => {
        if (!targetDir || clipboardPaths.length === 0) return;
        try {
          if (clipboardMode === "cut") {
            await batchMoveInto(clipboardPaths, targetDir);
            clearClipboard(workspaceId);
          } else {
            await batchCopyInto(clipboardPaths, targetDir);
          }
          qc.invalidateQueries({ queryKey: ["dir"] });
        } catch (err) {
          setError(describeError(err));
        }
      },
    });
    items.push({ type: "separator" });
    items.push({
      type: "item",
      id: "copyPath",
      label: t("files.copyPath"),
      icon: "copy",
      disabled: selectedPaths.length === 0,
      onSelect: () => {
        const text = selectedPaths.join("\n");
        void navigator.clipboard?.writeText(text).catch(() => {});
      },
    });
    const rootFiles = (rootQuery.data ?? []).map((e) => e.name);
    const sdkConfigs = parseSdkConfigs(sdkQuery.data ?? null);
    const runCommand = singleSelected !== null && !menuIsDir
      ? languageToRunCommand(languageForPath(singleSelected as string), singleSelected as string, sdkConfigs)
      : null;
    const buildCmd = detectBuildCommand(rootFiles, sdkConfigs);
    items.push({ type: "separator" });
    if (!menuIsDir) {
      items.push({
        type: "item",
        id: "runInSandbox",
        label: t("files.runInSandbox"),
        disabled: runCommand === null,
        onSelect: () => runCommand !== null && createRunTerminal(runCommand, t("files.runInSandbox")),
      });
    } else {
      items.push({
        type: "item",
        id: "runProjectInSandbox",
        label: t("files.runProjectInSandbox"),
        disabled: buildCmd === null,
        onSelect: () => buildCmd !== null && createRunTerminal(buildCmd, t("files.runProjectInSandbox")),
      });
    }
    return items;
  }

  async function confirmDelete(): Promise<void> {
    try {
      await batchDelete(selectedPaths);
      qc.invalidateQueries({ queryKey: ["dir"] });
      clearSelection(workspaceId);
      setDeleteOpen(false);
    } catch (err) {
      setError(describeError(err));
      setDeleteOpen(false);
    }
  }

  return (
    <NodeCtx.Provider value={ctxValue}>
      <div
        data-filetree-root="true"
        onContextMenu={(e) => {
          if (e.target === e.currentTarget) {
            e.preventDefault();
            setMenu({ x: e.clientX, y: e.clientY, path: "", isDir: true });
          }
        }}
      >
        {!hasDirectories && (
          <div className="flex flex-col items-center gap-2 py-4">
            <p className="text-xs text-ink-muted">{t("files.noWorkDir")}</p>
            <button
              type="button"
              onClick={() => void handleAddDir()}
              className="flex items-center gap-1 rounded border border-dashed border-ink-muted/40 px-2 py-1 text-xs text-ink-muted hover:bg-surface-overlay hover:text-ink-accent"
            >
              {t("files.addWorkDir")}
            </button>
          </div>
        )}
        {hasDirectories && error && (
          <p className="mb-1 text-xs text-state-danger" onClick={() => setError(null)}>
            {t("files.opFailed")}: {error}
          </p>
        )}
        {rootQuery.isError && (
          <p className="text-xs text-state-danger">
            {t("files.loadFailedDir")}: {describeError(rootQuery.error)}
          </p>
        )}
        {rootQuery.isLoading && <p className="text-xs text-ink-muted">…</p>}
        {(rootQuery.data ?? []).map((entry) =>
          entry.isDir ? (
            <DirNode key={entry.name} parent="" name={entry.name} depth={0} />
          ) : (
            <LeafNode key={entry.name} parent="" name={entry.name} depth={0} />
          ),
        )}
        <ProductsNode workspaceId={workspaceId} />
        {creating && creating.parent === "" && (
          <InlineNameInput
            depth={0}
            isDir={creating.isDir}
            onCancel={() => setCreating(null)}
            onSubmit={(name) => onCreateSubmit("", name, creating.isDir)}
          />
        )}
        {hasDirectories && !rootQuery.isLoading && (rootQuery.data?.length ?? 0) === 0 && !rootQuery.isError && (
          <p className="text-xs text-ink-muted">{t("files.dirEmpty")}</p>
        )}
      </div>
      <ContextMenu
        open={menu !== null}
        x={menu?.x ?? 0}
        y={menu?.y ?? 0}
        items={buildMenuItems()}
        onClose={() => setMenu(null)}
      />
      <DeleteConfirmDialog
        open={deleteOpen}
        paths={selectedPaths}
        onConfirm={() => void confirmDelete()}
        onCancel={() => setDeleteOpen(false)}
      />
    </NodeCtx.Provider>
  );
}

function DirNode({ parent, name, depth }: { parent: string; name: string; depth: number }): ReactNode {
  const ctx = useNodeCtx();
  // P2-N: expansion lives in the uiStore bucket (keyed by workspace + focused
  // directory), so it survives remounts, area/view switches, focus-directory
  // and workspace switches, and app restarts — and is shared across hosts.
  const expandedPaths = useUiStore((s) => (ctx.treeBucketKey !== null ? s.expandedByDir[ctx.treeBucketKey] : undefined));
  const path = joinPath(parent, name);
  const open = expandedPaths?.includes(path) ?? false;
  // B1 (P2-N 登记清偿): key 与调用都带 workspaceId——同 path 的子目录列表
  // 跨工作区不串缓存、不串数据（listDir 的后端按 workspaceId 解析工作区）。
  const childrenQuery = useQuery({
    queryKey: ["dir", ctx.workspaceId, path],
    queryFn: () => ipc.listDir(path, ctx.workspaceId),
    enabled: open,
  });
  const selected = ctx.selectedPaths.includes(path);
  const isRenaming = ctx.renaming === path;

  return (
    <div>
      {isRenaming ? (
        <InlineRenameInput
          depth={depth}
          initialName={name}
          onCancel={ctx.onRenameCancel}
          onSubmit={(newName) => ctx.onRenameSubmit(path, joinPath(parent, newName))}
        />
      ) : (
        <button
          type="button"
          data-path={path}
          onClick={(e) => {
            ctx.onNodeClick(e, path, true);
            if (!e.ctrlKey && !e.metaKey && !e.shiftKey && ctx.treeBucketKey !== null) {
              ctx.toggleTreeDir(path);
            }
          }}
          onContextMenu={(e) => ctx.onNodeContextMenu(e, path, true)}
          aria-expanded={open}
          className={`block w-full truncate rounded text-left text-sm focus-visible:ring-2 focus-visible:ring-ink-accent ${
            selected ? "bg-surface-overlay text-ink-accent" : "text-ink hover:bg-surface-overlay"
          }`}
          style={{ paddingLeft: depth * 12 + 8 }}
        >
          <span aria-hidden="true" className="mr-1 inline-block w-3 text-ink-muted">
            {open ? "▾" : "▸"}
          </span>
          {name}
        </button>
      )}
      {open && (
        <div>
          {childrenQuery.isError && (
            <p className="text-xs text-state-danger" style={{ paddingLeft: depth * 12 + 24 }}>
              {describeError(childrenQuery.error)}
            </p>
          )}
          {ctx.creating && ctx.creating.parent === path && (
            <InlineNameInput
              depth={depth + 1}
              isDir={ctx.creating.isDir}
              onCancel={ctx.onCreateCancel}
              onSubmit={(nm) => ctx.onCreateSubmit(path, nm, ctx.creating!.isDir)}
            />
          )}
          {(childrenQuery.data ?? []).map((entry) =>
            entry.isDir ? (
              <DirNode key={entry.name} parent={path} name={entry.name} depth={depth + 1} />
            ) : (
              <LeafNode key={entry.name} parent={path} name={entry.name} depth={depth + 1} />
            ),
          )}
          {!childrenQuery.isLoading && (childrenQuery.data?.length ?? 0) === 0 && (
            <p className="text-xs text-ink-muted" style={{ paddingLeft: depth * 12 + 24 }}>
              —
            </p>
          )}
        </div>
      )}
    </div>
  );
}

function LeafNode({ parent, name, depth }: { parent: string; name: string; depth: number }): ReactNode {
  const ctx = useNodeCtx();
  const activeFile = useUiStore((s) => s.editorByWorkspace[ctx.workspaceId]?.activeFile ?? null);
  const path = joinPath(parent, name);
  const selected = ctx.selectedPaths.includes(path);
  const isRenaming = ctx.renaming === path;
  const isActive = activeFile === path;

  if (isRenaming) {
    return (
      <InlineRenameInput
        depth={depth}
        initialName={name}
        onCancel={ctx.onRenameCancel}
        onSubmit={(newName) => ctx.onRenameSubmit(path, joinPath(parent, newName))}
      />
    );
  }

  return (
    <button
      type="button"
      data-path={path}
      onClick={(e) => ctx.onNodeClick(e, path, false)}
      onContextMenu={(e) => ctx.onNodeContextMenu(e, path, false)}
      aria-current={isActive ? "true" : undefined}
      className={`block w-full truncate rounded text-left text-sm focus-visible:ring-2 focus-visible:ring-ink-accent ${
        selected
          ? "bg-surface-overlay text-ink-accent"
          : isActive
            ? "bg-surface-overlay text-ink-accent"
            : "text-ink-muted hover:bg-surface-overlay"
      } ${isActive ? "border-l-2 border-ink-accent" : ""}`}
      style={{ paddingLeft: depth * 12 + 8 + (isActive ? 14 : 16) }}
    >
      {name}
    </button>
  );
}

const PRODUCTS_SENTINEL = "::products";

function ProductsNode({ workspaceId }: { workspaceId: string }): ReactNode {
  const { t } = useTranslation();
  // P2-N: the Products node is workspace-scoped (not tied to a focused
  // directory), so it gets its own bucket; the sentinel path cannot collide
  // with real relative paths (those never start with "::").
  const productsBucketKey = treeBucketKey(workspaceId, "products");
  const open = useUiStore((s) => s.expandedByDir[productsBucketKey]?.includes(PRODUCTS_SENTINEL) ?? false);
  const openProduct = useUiStore((s) => s.openProduct);
  const productsQuery = useQuery({
    queryKey: ["products", workspaceId],
    queryFn: () => ipc.productList(null, workspaceId, null),
    enabled: open,
  });

  const products = productsQuery.data ?? [];
  const kindLabel = (kind: string): string => {
    const map: Record<string, string> = {
      tool_result: "Tool Result",
      subagent_result: "Subagent",
      search_result: "Search",
      sandbox_output: "Sandbox Output",
      sandbox_artifact: "Sandbox Artifact",
      terminal_log: "Terminal Log",
      evolution_snapshot: "Evolution",
    };
    return map[kind] ?? kind;
  };

  return (
    <div>
      <button
        type="button"
        onClick={() => useUiStore.getState().toggleTreeDir(productsBucketKey, PRODUCTS_SENTINEL)}
        aria-expanded={open}
        className="block w-full truncate rounded text-left text-sm text-ink-muted hover:bg-surface-overlay"
        style={{ paddingLeft: 8 }}
      >
        <span aria-hidden="true" className="mr-1 inline-block w-3 text-ink-muted">
          {open ? "▾" : "▸"}
        </span>
        {t("files.products", { defaultValue: "Products" })}
      </button>
      {open && (
        <div>
          {productsQuery.isLoading && (
            <p className="text-xs text-ink-muted" style={{ paddingLeft: 24 }}>…</p>
          )}
          {productsQuery.isError && (
            <p className="text-xs text-state-danger" style={{ paddingLeft: 24 }}>
              {describeError(productsQuery.error)}
            </p>
          )}
          {products.length === 0 && !productsQuery.isLoading && !productsQuery.isError && (
            <p className="text-xs text-ink-muted" style={{ paddingLeft: 24 }}>—</p>
          )}
          {products.map((p) => (
            <button
              key={p.id}
              type="button"
              onClick={() => openProduct(p.id, `${kindLabel(p.kind)}/${p.key}`, workspaceId)}
              className="block w-full truncate rounded text-left text-xs text-ink-muted hover:bg-surface-overlay"
              style={{ paddingLeft: 24 }}
              title={p.abs_path}
            >
              {kindLabel(p.kind)} / {p.key}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

function InlineNameInput({
  depth,
  isDir,
  onCancel,
  onSubmit,
}: {
  depth: number;
  isDir: boolean;
  onCancel: () => void;
  onSubmit: (name: string) => void;
}): ReactNode {
  const { t } = useTranslation();
  const [name, setName] = useState("");
  const [invalid, setInvalid] = useState(false);

  function commit(): void {
    if (!name.trim()) {
      onCancel();
      return;
    }
    if (ILLEGAL_NAME_CHARS.test(name)) {
      setInvalid(true);
      return;
    }
    onSubmit(name.trim());
  }

  return (
    <div className="flex items-center" style={{ paddingLeft: depth * 12 + 8 }}>
      <span aria-hidden="true" className="mr-1 inline-block w-3 text-ink-muted">
        {isDir ? "▸" : ""}
      </span>
      <input
        autoFocus
        type="text"
        value={name}
        onChange={(e) => {
          setName(e.target.value);
          setInvalid(false);
        }}
        onBlur={commit}
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            commit();
          } else if (e.key === "Escape") {
            e.preventDefault();
            onCancel();
          }
        }}
        placeholder={isDir ? t("files.newFolder") : t("files.newFile")}
        className={`w-full rounded border bg-surface px-1 py-0.5 text-sm text-ink focus-visible:ring-2 focus-visible:ring-ink-accent ${
          invalid ? "border-state-danger" : "border-ink-muted/40"
        }`}
      />
    </div>
  );
}

function InlineRenameInput({
  depth,
  initialName,
  onCancel,
  onSubmit,
}: {
  depth: number;
  initialName: string;
  onCancel: () => void;
  onSubmit: (newName: string) => void;
}): ReactNode {
  const [name, setName] = useState(initialName);
  const [invalid, setInvalid] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (inputRef.current) {
      inputRef.current.focus();
      const dot = initialName.lastIndexOf(".");
      if (dot > 0) inputRef.current.setSelectionRange(0, dot);
      else inputRef.current.select();
    }
  }, [initialName]);

  function commit(): void {
    if (!name.trim() || name.trim() === initialName) {
      onCancel();
      return;
    }
    if (ILLEGAL_NAME_CHARS.test(name)) {
      setInvalid(true);
      return;
    }
    onSubmit(name.trim());
  }

  return (
    <div className="flex items-center" style={{ paddingLeft: depth * 12 + 8 }}>
      <input
        ref={inputRef}
        type="text"
        value={name}
        onChange={(e) => {
          setName(e.target.value);
          setInvalid(false);
        }}
        onBlur={commit}
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            commit();
          } else if (e.key === "Escape") {
            e.preventDefault();
            onCancel();
          }
        }}
        className={`w-full rounded border bg-surface px-1 py-0.5 text-sm text-ink focus-visible:ring-2 focus-visible:ring-ink-accent ${
          invalid ? "border-state-danger" : "border-ink-muted/40"
        }`}
      />
    </div>
  );
}
