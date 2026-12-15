import type { ReactNode } from "react";
import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useMutation, useQuery } from "@tanstack/react-query";
import { IpcCommandError, ipc } from "../../lib/ipc/client";
import { Button } from "../../components/ui/Button";
import { Icon } from "../../components/ui/Icon/Icon";
import { useUiStore } from "../../lib/store/uiStore";
import { AgentBindingGuide } from "./AgentBindingGuide";
import { useCommitAgentPref } from "./useCommitAgentPref";

interface AiCommitBarProps {
  currentMessage: string;
  onMessageChange: (message: string) => void;
  workspaceId: string | null;
  /** Lets the parent lock the message box/commit button while a turn runs. */
  onGeneratingChange?: (generating: boolean) => void;
}

interface GenerateVars {
  agent: { kind: string; id: string } | null;
  requestId: string;
}

const AI_COMMIT_ERROR_KEYS: Record<string, string> = {
  "ai_commit.no_staged_changes": "git.aiCommit.noStagedChanges",
  "ai_commit.agent_unavailable": "git.aiCommit.agentUnavailable",
  "ai_commit.generation_failed": "git.aiCommit.generationFailed",
  "ai_commit.empty_result": "git.aiCommit.emptyResult",
  "ai_commit.timeout": "git.aiCommit.timeout",
  "ai_commit.cancelled": "git.aiCommit.cancelled",
};

function newRequestId(): string {
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

export function AiCommitBar({
  currentMessage,
  onMessageChange,
  workspaceId,
  onGeneratingChange,
}: AiCommitBarProps): ReactNode {
  const { t } = useTranslation();
  const pref = useCommitAgentPref();
  const setView = useUiStore((s) => s.setView);
  const setSettingsInitialTab = useUiStore((s) => s.setSettingsInitialTab);
  const [errorCode, setErrorCode] = useState<string | null>(null);
  const [showTruncated, setShowTruncated] = useState(false);
  const [elapsedMs, setElapsedMs] = useState<number | null>(null);
  const [generatedBy, setGeneratedBy] = useState<string | null>(null);
  const [cancelling, setCancelling] = useState(false);

  const requestIdRef = useRef<string | null>(null);
  const messageAtStartRef = useRef("");
  const cancelledRef = useRef(false);
  const mountedRef = useRef(true);

  const agentsQuery = useQuery({
    queryKey: ["ai-commit-agents"],
    queryFn: ipc.listCommitAgents,
  });

  const generateMut = useMutation({
    mutationFn: (vars: GenerateVars) =>
      ipc.aiCommitGenerate(workspaceId, vars.agent ?? undefined, vars.requestId),
    onSuccess: (result, vars) => {
      if (!mountedRef.current || requestIdRef.current !== vars.requestId) return;
      requestIdRef.current = null;
      if (cancelledRef.current) {
        cancelledRef.current = false;
        return;
      }
      setErrorCode(null);
      // The box is locked while generating, so this is the content the user
      // actually saw when they clicked Generate.
      if (messageAtStartRef.current.trim().length > 0) {
        const ok = window.confirm(t("git.aiCommit.overwriteWarning"));
        if (!ok) return;
      }
      setShowTruncated(result.truncated);
      setElapsedMs(result.elapsedMs);
      setGeneratedBy(result.agentName);
      onMessageChange(result.message);
    },
    onError: (e: unknown, vars) => {
      if (!mountedRef.current || requestIdRef.current !== vars.requestId) return;
      requestIdRef.current = null;
      if (cancelledRef.current) {
        cancelledRef.current = false;
        setErrorCode(null);
        return;
      }
      if (e instanceof IpcCommandError) {
        setErrorCode(e.code);
      } else {
        setErrorCode("ai_commit.generation_failed");
      }
    },
  });

  useEffect(() => {
    onGeneratingChange?.(generateMut.isPending);
  }, [generateMut.isPending, onGeneratingChange]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      const id = requestIdRef.current;
      requestIdRef.current = null;
      // Leaving the page must not leave a CLI agent running.
      if (id != null) {
        void ipc.aiCommitCancel(id).catch(() => undefined);
      }
    };
  }, []);

  const agents = agentsQuery.data ?? [];
  const hasAgents = agents.length > 0;
  const selectedAgent = pref.selectedAgent;
  const selectedExists =
    selectedAgent != null &&
    agents.some((a) => a.kind === selectedAgent.kind && a.id === selectedAgent.id);

  const handleGenerate = () => {
    setErrorCode(null);
    setShowTruncated(false);
    setElapsedMs(null);
    setGeneratedBy(null);
    cancelledRef.current = false;

    if (selectedAgent != null && !selectedExists) {
      // Do not silently fall back to the default provider: the user would
      // get a message from a different agent than the one shown.
      setErrorCode("ai_commit.agent_unavailable");
      return;
    }

    if (!pref.sensitiveAcknowledged) {
      const ok = window.confirm(t("git.aiCommit.sensitiveWarning"));
      if (!ok) return;
      pref.markSensitiveAcknowledged();
    }

    const requestId = newRequestId();
    requestIdRef.current = requestId;
    messageAtStartRef.current = currentMessage;
    generateMut.mutate({ agent: selectedAgent, requestId });
  };

  const handleCancel = () => {
    const id = requestIdRef.current;
    if (id == null) return;
    cancelledRef.current = true;
    setCancelling(true);
    void ipc
      .aiCommitCancel(id)
      .catch(() => undefined)
      .finally(() => {
        if (mountedRef.current) setCancelling(false);
      });
  };

  const errorMessage =
    errorCode != null
      ? t(AI_COMMIT_ERROR_KEYS[errorCode] ?? "git.aiCommit.generationFailed")
      : null;

  return (
    <div className="mt-1.5 flex flex-col gap-1">
      <div className="flex items-center gap-1.5">
        <select
          aria-label={t("git.aiCommit.selectAgent")}
          className="min-w-0 flex-1 rounded border border-ink-muted/30 bg-surface px-1.5 py-1 text-xs text-ink"
          value={
            selectedExists && selectedAgent != null
              ? `${selectedAgent.kind}:${selectedAgent.id}`
              : ""
          }
          disabled={!hasAgents || generateMut.isPending}
          onChange={(ev) => {
            const val = ev.target.value;
            if (val === "") {
              pref.clearSelectedAgent();
            } else {
              const sep = val.indexOf(":");
              if (sep > 0) {
                pref.setSelectedAgent({
                  kind: val.slice(0, sep),
                  id: val.slice(sep + 1),
                });
              }
            }
          }}
        >
          <option value="">{t("git.aiCommit.defaultAgent")}</option>
          {agents.map((a) => (
            <option key={`${a.kind}:${a.id}`} value={`${a.kind}:${a.id}`}>
              {a.name}
              {a.isDefault ? ` (${t("git.aiCommit.defaultAgent")})` : ""}
            </option>
          ))}
        </select>
        <Button
          variant="outline"
          size="sm"
          disabled={!hasAgents || generateMut.isPending}
          onClick={handleGenerate}
        >
          <Icon name="commit" size={14} />
          {generateMut.isPending
            ? t("git.aiCommit.loading")
            : t("git.aiCommit.generate")}
        </Button>
        {generateMut.isPending && (
          <Button variant="ghost" size="sm" disabled={cancelling} onClick={handleCancel}>
            {cancelling ? t("git.aiCommit.cancelling") : t("git.aiCommit.cancel")}
          </Button>
        )}
      </div>

      {!hasAgents && agentsQuery.isFetched && <AgentBindingGuide />}

      {selectedAgent != null && !selectedExists && hasAgents && (
        <p role="alert" className="text-xs text-state-warn">
          {t("git.aiCommit.agentInvalid.warning")}{" "}
          <button
            type="button"
            className="underline"
            onClick={() => {
              setSettingsInitialTab("roles");
              setView("settings");
            }}
          >
            {t("git.aiCommit.agentInvalid.goSettings")}
          </button>
        </p>
      )}

      {errorMessage != null && (
        <p role="alert" className="text-xs text-danger">
          {errorMessage}
          <button
            type="button"
            className="ml-1.5 underline"
            onClick={() => {
              setErrorCode(null);
              handleGenerate();
            }}
          >
            {t("common.retry")}
          </button>
        </p>
      )}

      {showTruncated && (
        <p className="text-xs text-state-warn">{t("git.aiCommit.truncated")}</p>
      )}

      {generatedBy != null && elapsedMs != null && (
        <p className="text-xs text-ink-muted">
          {t("git.aiCommit.generatedBy", {
            agent:
              generatedBy.length > 0 ? generatedBy : t("git.aiCommit.defaultAgent"),
            seconds: (elapsedMs / 1000).toFixed(1),
          })}
        </p>
      )}
    </div>
  );
}
