import type { ReactNode } from "react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { McpServerDto, McpServerInput } from "../../lib/ipc/bindings.gen";
import { AsyncBoundary } from "../../components/ui/AsyncBoundary";
import { describeError } from "../../i18n";
import { ipc } from "../../lib/ipc/client";
import { toast } from "../../lib/store/toastStore";

type Draft = {
  id: string | null;
  name: string;
  kind: "stdio" | "http";
  program: string;
  argsText: string;
  url: string;
  envsText: string;
  headersText: string;
  enabled: boolean;
};

const EMPTY: Draft = {
  id: null,
  name: "",
  kind: "stdio",
  program: "",
  argsText: "",
  url: "",
  envsText: "",
  headersText: "",
  enabled: true,
};

/** Parses "KEY=value" lines into the wire key/value pairs. */
function parsePairs(text: string): { key: string; value: string }[] {
  return text
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.includes("="))
    .map((line) => {
      const index = line.indexOf("=");
      return { key: line.slice(0, index).trim(), value: line.slice(index + 1) };
    });
}

function formatPairs(pairs: { key: string; value: string }[] | undefined): string {
  return (pairs ?? []).map((pair) => `${pair.key}=${pair.value}`).join("\n");
}

function toInput(draft: Draft): McpServerInput {
  const transport =
    draft.kind === "stdio"
      ? {
          kind: "stdio" as const,
          program: draft.program.trim(),
          args: draft.argsText
            .split("\n")
            .map((line) => line.trim())
            .filter(Boolean),
          envs: parsePairs(draft.envsText),
        }
      : {
          kind: "http" as const,
          url: draft.url.trim(),
          headers: parsePairs(draft.headersText),
        };
  return {
    id: draft.id,
    name: draft.name.trim(),
    transport,
    enabled: draft.enabled,
  };
}

function draftFrom(server: McpServerDto): Draft {
  if (server.transport.kind === "stdio") {
    return {
      id: server.id,
      name: server.name,
      kind: "stdio",
      program: server.transport.program,
      argsText: (server.transport.args ?? []).join("\n"),
      url: "",
      envsText: formatPairs(server.transport.envs),
      headersText: "",
      enabled: server.enabled,
    };
  }
  return {
    id: server.id,
    name: server.name,
    kind: "http",
    program: "",
    argsText: "",
    url: server.transport.url,
    envsText: "",
    headersText: formatPairs(server.transport.headers),
    enabled: server.enabled,
  };
}

function McpToolList({ serverId }: { serverId: string }): ReactNode {
  const { t } = useTranslation();
  const query = useQuery({
    queryKey: ["mcp-tools", serverId],
    queryFn: () => ipc.listMcpTools(serverId),
  });
  if (query.isLoading) return <p className="mt-1 text-xs text-ink-muted">{t("common.loading")}</p>;
  if (query.isError) return <p className="mt-1 text-xs text-state-danger">{describeError(query.error)}</p>;
  const tools = query.data ?? [];
  return (
    <ul className="mt-1 flex flex-col gap-0.5 rounded bg-surface-base/60 p-2 font-mono text-[11px] text-ink-muted">
      {tools.length === 0 ? (
        <li>{t("settings.mcp.noTools")}</li>
      ) : (
        tools.map((tool) => (
          <li key={tool.name} className="flex items-center gap-2">
            <span className={tool.approved ? "text-state-ok" : "text-state-warn"}>
              {tool.approved ? "✓" : "…"}
            </span>
            <span className="text-ink">{tool.name}</span>
            <span className="truncate">{tool.description}</span>
          </li>
        ))
      )}
    </ul>
  );
}

function field(label: string, children: ReactNode): ReactNode {
  return (
    <label className="flex flex-col gap-1 text-xs text-ink-muted">
      <span>{label}</span>
      {children}
    </label>
  );
}

/** Settings → MCP: server registry, enablement and tool approval (ADR-0045 T1.2). */
export function McpSection(): ReactNode {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const query = useQuery({ queryKey: ["mcp-servers"], queryFn: ipc.listMcpServers });
  const [draft, setDraft] = useState<Draft>(EMPTY);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [confirmingId, setConfirmingId] = useState<string | null>(null);

  const invalidate = () => void qc.invalidateQueries({ queryKey: ["mcp-servers"] });

  const saveMut = useMutation({
    mutationFn: (input: McpServerInput) => ipc.upsertMcpServer(input),
    onSuccess: () => {
      setDraft(EMPTY);
      invalidate();
      toast.success(t("settings.mcp.saved"));
    },
    onError: (error) => toast.error(`${t("settings.mcp.saveFailed")}: ${describeError(error)}`),
  });

  const deleteMut = useMutation({
    mutationFn: (id: string) => ipc.deleteMcpServer(id),
    onSuccess: () => {
      setConfirmingId(null);
      invalidate();
      toast.success(t("settings.mcp.deleted"));
    },
    onError: (error) => toast.error(`${t("settings.mcp.deleteFailed")}: ${describeError(error)}`),
  });

  const toggleMut = useMutation({
    mutationFn: ({ id, enabled }: { id: string; enabled: boolean }) =>
      ipc.setMcpServerEnabled(id, enabled),
    onSuccess: invalidate,
    onError: (error) => toast.error(describeError(error)),
  });

  const approveMut = useMutation({
    mutationFn: (id: string) => ipc.approveMcpServer(id),
    onSuccess: () => {
      invalidate();
      toast.success(t("settings.mcp.approved"));
    },
    onError: (error) => toast.error(`${t("settings.mcp.approveFailed")}: ${describeError(error)}`),
  });

  const update = (patch: Partial<Draft>) => setDraft((current) => ({ ...current, ...patch }));

  return (
    <section aria-label={t("settings.mcp.heading")} className="mb-3">
      <h3 className="mb-1 text-sm font-semibold text-ink">{t("settings.mcp.heading")}</h3>
      <p className="mb-2 text-xs text-ink-muted">{t("settings.mcp.hint")}</p>

      <div className="mb-3 flex flex-col gap-2 rounded border border-ink-muted/40 bg-surface-raised p-3">
        <div className="flex flex-wrap gap-2">
          {field(
            t("settings.mcp.name"),
            <input
              aria-label={t("settings.mcp.name")}
              value={draft.name}
              onChange={(event) => update({ name: event.target.value })}
              className="rounded border border-ink-muted bg-surface-base px-2 py-1 text-xs text-ink"
            />,
          )}
          {field(
            t("settings.mcp.kind"),
            <select
              aria-label={t("settings.mcp.kind")}
              value={draft.kind}
              onChange={(event) => update({ kind: event.target.value as Draft["kind"] })}
              className="rounded border border-ink-muted bg-surface-base px-2 py-1 text-xs text-ink"
            >
              <option value="stdio">stdio</option>
              <option value="http">http</option>
            </select>,
          )}
        </div>
        {draft.kind === "stdio" ? (
          <>
            {field(
              t("settings.mcp.program"),
              <input
                aria-label={t("settings.mcp.program")}
                value={draft.program}
                onChange={(event) => update({ program: event.target.value })}
                placeholder="npx"
                className="rounded border border-ink-muted bg-surface-base px-2 py-1 text-xs text-ink"
              />,
            )}
            {field(
              t("settings.mcp.args"),
              <textarea
                aria-label={t("settings.mcp.args")}
                value={draft.argsText}
                onChange={(event) => update({ argsText: event.target.value })}
                rows={3}
                className="rounded border border-ink-muted bg-surface-base px-2 py-1 font-mono text-xs text-ink"
              />,
            )}
            {field(
              t("settings.mcp.envs"),
              <textarea
                aria-label={t("settings.mcp.envs")}
                value={draft.envsText}
                onChange={(event) => update({ envsText: event.target.value })}
                rows={2}
                placeholder="KEY=value"
                className="rounded border border-ink-muted bg-surface-base px-2 py-1 font-mono text-xs text-ink"
              />,
            )}
          </>
        ) : (
          <>
            {field(
              t("settings.mcp.url"),
              <input
                aria-label={t("settings.mcp.url")}
                value={draft.url}
                onChange={(event) => update({ url: event.target.value })}
                placeholder="https://example.com/mcp"
                className="rounded border border-ink-muted bg-surface-base px-2 py-1 text-xs text-ink"
              />,
            )}
            {field(
              t("settings.mcp.headers"),
              <textarea
                aria-label={t("settings.mcp.headers")}
                value={draft.headersText}
                onChange={(event) => update({ headersText: event.target.value })}
                rows={2}
                placeholder="Authorization=Bearer ..."
                className="rounded border border-ink-muted bg-surface-base px-2 py-1 font-mono text-xs text-ink"
              />,
            )}
          </>
        )}
        <div className="flex items-center gap-2">
          <label className="flex items-center gap-1 text-xs text-ink-muted">
            <input
              type="checkbox"
              checked={draft.enabled}
              onChange={(event) => update({ enabled: event.target.checked })}
            />
            {t("common.enabled")}
          </label>
          <button
            type="button"
            disabled={saveMut.isPending}
            onClick={() => saveMut.mutate(toInput(draft))}
            className="rounded border border-ink-accent px-2 py-0.5 text-xs text-ink-accent hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent disabled:opacity-50"
          >
            {draft.id === null ? t("settings.mcp.add") : t("settings.mcp.update")}
          </button>
          {draft.id !== null ? (
            <button
              type="button"
              onClick={() => setDraft(EMPTY)}
              className="rounded border border-ink-muted px-2 py-0.5 text-xs text-ink-muted hover:bg-surface-overlay"
            >
              {t("common.cancel")}
            </button>
          ) : null}
        </div>
      </div>

      <AsyncBoundary
        isLoading={query.isLoading}
        error={query.error}
        isEmpty={(query.data?.length ?? 0) === 0}
        emptyLabel={t("settings.mcp.empty")}
        onRetry={() => void query.refetch()}
      >
        <ul className="flex flex-col gap-2">
          {(query.data ?? []).map((server) => (
            <li key={server.id} className="rounded border border-ink-muted/40 bg-surface-raised p-3 text-xs">
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-sm font-medium text-ink">{server.name}</span>
                <span className="rounded bg-ink-accent/20 px-1.5 py-0.5 text-[10px] text-ink-accent">
                  {server.transport.kind}
                </span>
                <span
                  className={
                    server.approvalState === "approved" ? "text-state-ok" : "text-state-warn"
                  }
                >
                  {server.approvalState === "approved"
                    ? t("settings.mcp.stateApproved")
                    : t("settings.mcp.statePending")}
                </span>
                <span className={server.enabled ? "text-state-ok" : "text-ink-muted"}>
                  {server.enabled ? t("common.enabled") : t("common.disabled")}
                </span>
              </div>
              <p className="mt-0.5 font-mono text-ink-muted">
                {server.transport.kind === "stdio"
                  ? `${server.transport.program} ${(server.transport.args ?? []).join(" ")}`
                  : server.transport.url}
              </p>
              <div className="mt-1.5 flex flex-wrap gap-2">
                <button
                  type="button"
                  onClick={() => toggleMut.mutate({ id: server.id, enabled: !server.enabled })}
                  className="rounded border border-ink-muted px-2 py-0.5 text-xs text-ink hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  {server.enabled ? t("common.disable") : t("common.enable")}
                </button>
                {server.approvalState !== "approved" ? (
                  <button
                    type="button"
                    onClick={() => approveMut.mutate(server.id)}
                    className="rounded border border-state-warn px-2 py-0.5 text-xs text-state-warn hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent"
                  >
                    {t("settings.mcp.approve")}
                  </button>
                ) : null}
                <button
                  type="button"
                  onClick={() => setDraft(draftFrom(server))}
                  className="rounded border border-ink-muted px-2 py-0.5 text-xs text-ink-muted hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  {t("settings.mcp.edit")}
                </button>
                <button
                  type="button"
                  aria-expanded={expanded === server.id}
                  onClick={() => setExpanded(expanded === server.id ? null : server.id)}
                  className="rounded border border-ink-muted px-2 py-0.5 text-xs text-ink-muted hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  {t("settings.mcp.tools")}
                </button>
                {confirmingId === server.id ? (
                  <button
                    type="button"
                    onClick={() => deleteMut.mutate(server.id)}
                    className="rounded border border-state-danger px-2 py-0.5 text-xs text-state-danger hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent"
                  >
                    {t("settings.mcp.deleteConfirm")}
                  </button>
                ) : (
                  <button
                    type="button"
                    onClick={() => setConfirmingId(server.id)}
                    className="rounded border border-ink-muted px-2 py-0.5 text-xs text-ink-muted hover:bg-surface-overlay focus-visible:ring-2 focus-visible:ring-ink-accent"
                  >
                    {t("common.delete")}
                  </button>
                )}
              </div>
              {expanded === server.id ? <McpToolList serverId={server.id} /> : null}
            </li>
          ))}
        </ul>
      </AsyncBoundary>
      <p className="mt-2 text-[11px] text-ink-muted">{t("settings.mcp.restartHint")}</p>
    </section>
  );
}
