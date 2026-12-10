import type { ReactNode } from "react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { describeError } from "../../i18n";
import type { EvolutionSettingsDto } from "../../lib/ipc/bindings.gen";
import { ipc } from "../../lib/ipc/client";
import { toast } from "../../lib/store/toastStore";
import { ToolTagInput } from "./ToolTagInput";

type RefineStrategy = "prompt_note" | "memory" | "skill" | "sub_agent_spec";
type SkillFormat = "skill_md";
type RetrievalStrategy = "keyword" | "semantic" | "hybrid";

interface EvolutionSettingsState {
  onlineAuthorized: boolean;
  onlineAllowlist: string[];
  triggerFailures: number;
  minEditStrategy: RefineStrategy;
  evidenceThreshold: number;
  rollbackEnabled: boolean;
  skillCreationEnabled: boolean;
  skillFormat: SkillFormat;
  retentionDays: number;
  retrieval: RetrievalStrategy;
  /** Provider id whose endpoint serves embeddings; empty = embedding off. */
  embeddingProviderId: string;
  embeddingModel: string;
  embeddingTopK: number;
  minSimilarity: number;
  /** ADR-0048 §4: per-scope TTL (0 = never auto-retire). */
  sessionRetentionDays: number;
  projectRetentionDays: number;
  globalRetentionDays: number;
  decayHalfLifeHours: number;
}

const DEFAULTS: EvolutionSettingsState = {
  onlineAuthorized: false,
  onlineAllowlist: [],
  triggerFailures: 3,
  minEditStrategy: "prompt_note",
  evidenceThreshold: 0.8,
  rollbackEnabled: true,
  skillCreationEnabled: true,
  skillFormat: "skill_md",
  retentionDays: 90,
  retrieval: "keyword",
  embeddingProviderId: "",
  embeddingModel: "",
  embeddingTopK: 40,
  minSimilarity: 0.25,
  sessionRetentionDays: 14,
  projectRetentionDays: 90,
  globalRetentionDays: 0,
  decayHalfLifeHours: 138,
};

/** Four-dimension evolution settings panel (Continual Harness H=(ρ,G,K,M)). */
export function EvolutionSettingsPanel(): ReactNode {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [state, setState] = useState<EvolutionSettingsState>(DEFAULTS);

  const authQuery = useQuery({
    queryKey: ["onlineAuthorized"],
    queryFn: ipc.getOnlineAuthorized,
  });

  const authMut = useMutation({
    mutationFn: (authorized: boolean) => ipc.setOnlineAuthorized(authorized),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["onlineAuthorized"] });
      toast.success(t("settings.evolution.saved"));
    },
    onError: (e) => toast.error(`${t("settings.evolution.saveFailed")}: ${describeError(e)}`),
  });

  const settingsQuery = useQuery({
    queryKey: ["evolutionSettings"],
    queryFn: ipc.getEvolutionSettings,
  });

  // Hydrate the form once the stored policy arrives. Edits stay local until
  // the explicit save, so a slow query never clobbers what the user typed.
  useEffect(() => {
    const data = settingsQuery.data;
    if (!data) return;
    setState({
      onlineAuthorized: data.onlineLearning.authorized,
      onlineAllowlist: data.onlineLearning.allowlist,
      triggerFailures: data.refine.triggerFailures,
      minEditStrategy: data.refine.minEditStrategy,
      evidenceThreshold: data.refine.evidenceThreshold,
      rollbackEnabled: data.refine.rollbackEnabled,
      skillCreationEnabled: data.skillCreation.enabled,
      skillFormat: data.skillCreation.format,
      retentionDays: data.memoryPolicy.retentionDays,
      retrieval: data.memoryPolicy.retrieval,
      embeddingProviderId: data.memoryPolicy.embeddingProviderId ?? "",
      embeddingModel: data.memoryPolicy.embeddingModel ?? "",
      embeddingTopK: data.memoryPolicy.embeddingTopK ?? 40,
      minSimilarity: data.memoryPolicy.minSimilarity ?? 0.25,
      sessionRetentionDays: data.memoryPolicy.sessionRetentionDays ?? 14,
      projectRetentionDays: data.memoryPolicy.projectRetentionDays ?? 90,
      globalRetentionDays: data.memoryPolicy.globalRetentionDays ?? 0,
      decayHalfLifeHours: data.memoryPolicy.decayHalfLifeHours ?? 138,
    });
  }, [settingsQuery.data]);

  const saveMut = useMutation({
    mutationFn: (settings: EvolutionSettingsDto) => ipc.setEvolutionSettings(settings),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["evolutionSettings"] });
      void qc.invalidateQueries({ queryKey: ["memoryCoverage"] });
      toast.success(t("settings.evolution.saved"));
    },
    onError: (e) => toast.error(`${t("settings.evolution.saveFailed")}: ${describeError(e)}`),
  });

  const coverageQuery = useQuery({
    queryKey: ["memoryCoverage"],
    queryFn: ipc.memoryEmbeddingCoverage,
    enabled: Boolean(state.embeddingModel),
  });

  const save = () => {
    const data = settingsQuery.data;
    if (!data) return;
    const providerId = state.embeddingProviderId.trim();
    const model = state.embeddingModel.trim();
    saveMut.mutate({
      ...data,
      onlineLearning: { authorized: state.onlineAuthorized, allowlist: state.onlineAllowlist },
      refine: {
        triggerFailures: state.triggerFailures,
        minEditStrategy: state.minEditStrategy,
        evidenceThreshold: state.evidenceThreshold,
        rollbackEnabled: state.rollbackEnabled,
      },
      skillCreation: { enabled: state.skillCreationEnabled, format: state.skillFormat },
      memoryPolicy: {
        ...data.memoryPolicy,
        retentionDays: state.retentionDays,
        retrieval: state.retrieval,
        embeddingProviderId: providerId || null,
        embeddingModel: model || null,
        embeddingTopK: state.embeddingTopK,
        minSimilarity: state.minSimilarity,
        sessionRetentionDays: state.sessionRetentionDays,
        projectRetentionDays: state.projectRetentionDays,
        globalRetentionDays: state.globalRetentionDays,
        decayHalfLifeHours: state.decayHalfLifeHours,
      },
    });
  };

  const update = <K extends keyof EvolutionSettingsState>(
    key: K,
    value: EvolutionSettingsState[K],
  ) => setState((prev) => ({ ...prev, [key]: value }));

  // Render only once the stored settings have arrived: otherwise the
  // hydration effect could overwrite edits made against the placeholder
  // defaults (the race that silently saved empty embedding fields).
  if (settingsQuery.isLoading) {
    return null;
  }

  return (
    <section aria-label={t("settings.evolution.heading")} className="flex flex-col gap-3">
      <h3 className="text-sm font-semibold text-ink">{t("settings.evolution.heading")}</h3>

      {/* Dimension 1: Online learning allowlist */}
      <div className="sketch-card bg-surface-raised p-3">
        <h4 className="mb-2 text-xs font-semibold text-ink">
          {t("settings.evolution.online.title")}
        </h4>
        <p className="mb-2 text-[10px] text-ink-muted">
          {t("settings.evolution.online.description")}
        </p>
        <label className="mb-2 flex items-center gap-2 text-xs text-ink-muted">
          <input
            type="checkbox"
            checked={authQuery.data ?? state.onlineAuthorized}
            onChange={(e) => {
              update("onlineAuthorized", e.target.checked);
              authMut.mutate(e.target.checked);
            }}
            className="accent-[var(--nuomi-accent)]"
          />
          {t("settings.evolution.online.authorized")}
        </label>
        <label className="flex flex-col gap-1 text-xs text-ink-muted">
          {t("settings.evolution.online.allowlist")}
          <ToolTagInput
            value={state.onlineAllowlist}
            onChange={(next) => update("onlineAllowlist", next)}
            candidates={[]}
            placeholder="example.com"
            emptyHintLabel={t("settings.evolution.online.allowlistEmpty")}
          />
        </label>
      </div>

      {/* Dimension 2: Reflection / refine parameters */}
      <div className="sketch-card bg-surface-raised p-3">
        <h4 className="mb-2 text-xs font-semibold text-ink">
          {t("settings.evolution.refine.title")}
        </h4>
        <p className="mb-2 text-[10px] text-ink-muted">
          {t("settings.evolution.refine.description")}
        </p>
        <div className="grid grid-cols-2 gap-2">
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.refine.triggerFailures")}
            <input
              type="number"
              min={1}
              max={10}
              value={state.triggerFailures}
              onChange={(e) => update("triggerFailures", parseInt(e.target.value, 10) || 1)}
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            />
          </label>
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.refine.minEditStrategy")}
            <select
              value={state.minEditStrategy}
              onChange={(e) => update("minEditStrategy", e.target.value as RefineStrategy)}
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            >
              <option value="prompt_note">prompt_note</option>
              <option value="memory">memory</option>
              <option value="skill">skill</option>
              <option value="sub_agent_spec">sub_agent_spec</option>
            </select>
          </label>
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.refine.evidenceThreshold")}
            <span className="flex items-center gap-2">
              <input
                type="range"
                min={0.5}
                max={1}
                step={0.05}
                value={state.evidenceThreshold}
                onChange={(e) => update("evidenceThreshold", parseFloat(e.target.value))}
                className="flex-1 accent-[var(--nuomi-accent)]"
              />
              <span className="w-8 tabular-nums">{state.evidenceThreshold.toFixed(2)}</span>
            </span>
          </label>
          <label className="flex items-center gap-2 text-xs text-ink-muted">
            <input
              type="checkbox"
              checked={state.rollbackEnabled}
              onChange={(e) => update("rollbackEnabled", e.target.checked)}
              className="accent-[var(--nuomi-accent)]"
            />
            {t("settings.evolution.refine.rollbackEnabled")}
          </label>
        </div>
      </div>

      {/* Dimension 3: Auto skill creation */}
      <div className="sketch-card bg-surface-raised p-3">
        <h4 className="mb-2 text-xs font-semibold text-ink">
          {t("settings.evolution.skill.title")}
        </h4>
        <p className="mb-2 text-[10px] text-ink-muted">
          {t("settings.evolution.skill.description")}
        </p>
        <label className="mb-2 flex items-center gap-2 text-xs text-ink-muted">
          <input
            type="checkbox"
            checked={state.skillCreationEnabled}
            onChange={(e) => update("skillCreationEnabled", e.target.checked)}
            className="accent-[var(--nuomi-accent)]"
          />
          {t("settings.evolution.skill.enabled")}
        </label>
        <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
          {t("settings.evolution.skill.format")}
          <select
            value={state.skillFormat}
            onChange={(e) => update("skillFormat", e.target.value as SkillFormat)}
            className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
          >
            <option value="skill_md">SKILL.md</option>
          </select>
        </label>
      </div>

      {/* Dimension 4: Persistent memory policy */}
      <div className="sketch-card bg-surface-raised p-3">
        <h4 className="mb-2 text-xs font-semibold text-ink">
          {t("settings.evolution.memory.title")}
        </h4>
        <p className="mb-2 text-[10px] text-ink-muted">
          {t("settings.evolution.memory.description")}
        </p>
        <div className="grid grid-cols-2 gap-2">
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.memory.retentionDays")}
            <input
              type="number"
              min={1}
              max={365}
              value={state.retentionDays}
              onChange={(e) => update("retentionDays", parseInt(e.target.value, 10) || 1)}
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            />
          </label>
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.memory.retrieval")}
            <select
              value={state.retrieval}
              onChange={(e) => update("retrieval", e.target.value as RetrievalStrategy)}
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            >
              <option value="keyword">{t("settings.evolution.memory.retrievalKeyword")}</option>
              <option value="semantic">{t("settings.evolution.memory.retrievalSemantic")}</option>
              <option value="hybrid">{t("settings.evolution.memory.retrievalHybrid")}</option>
            </select>
          </label>
        </div>
        <div className="mt-2 grid grid-cols-2 gap-2">
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.memory.sessionRetentionDays")}
            <input
              type="number"
              min={1}
              max={365}
              value={state.sessionRetentionDays}
              onChange={(e) =>
                update("sessionRetentionDays", parseInt(e.target.value, 10) || 1)
              }
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            />
          </label>
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.memory.projectRetentionDays")}
            <input
              type="number"
              min={1}
              max={365}
              value={state.projectRetentionDays}
              onChange={(e) =>
                update("projectRetentionDays", parseInt(e.target.value, 10) || 1)
              }
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            />
          </label>
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.memory.globalRetentionDays")}
            <input
              type="number"
              min={0}
              max={3650}
              value={state.globalRetentionDays}
              onChange={(e) =>
                update("globalRetentionDays", parseInt(e.target.value, 10) || 0)
              }
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            />
          </label>
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.memory.decayHalfLifeHours")}
            <input
              type="number"
              min={0}
              max={8760}
              value={state.decayHalfLifeHours}
              onChange={(e) =>
                update("decayHalfLifeHours", parseInt(e.target.value, 10) || 0)
              }
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            />
          </label>
        </div>
        <div className="mt-2 grid grid-cols-2 gap-2">
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.memory.embeddingProvider")}
            <input
              type="text"
              value={state.embeddingProviderId}
              onChange={(e) => update("embeddingProviderId", e.target.value)}
              placeholder="provider-id"
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            />
          </label>
          <label className="flex flex-col gap-0.5 text-xs text-ink-muted">
            {t("settings.evolution.memory.embeddingModel")}
            <input
              type="text"
              value={state.embeddingModel}
              onChange={(e) => update("embeddingModel", e.target.value)}
              placeholder="embedding-model"
              className="rounded border border-ink-muted/40 bg-surface px-1.5 py-0.5 text-xs"
            />
          </label>
        </div>
        <p className="mt-1 text-[10px] text-ink-muted">
          {t("settings.evolution.memory.embeddingHint")}
        </p>
        {coverageQuery.data ? (
          <p className="mt-1 text-[10px] text-ink-muted">
            {t("settings.evolution.memory.coverage", {
              embedded: coverageQuery.data.embedded,
              active: coverageQuery.data.active,
            })}
          </p>
        ) : null}
        <div className="mt-2 flex justify-end">
          <button
            type="button"
            onClick={save}
            disabled={saveMut.isPending || !settingsQuery.data}
            className="rounded border border-ink-muted/40 bg-surface-overlay px-3 py-1 text-xs text-ink hover:bg-surface-raised disabled:opacity-50"
          >
            {saveMut.isPending
              ? t("settings.evolution.memory.saving")
              : t("settings.evolution.memory.save")}
          </button>
        </div>
      </div>
    </section>
  );
}
