/**
 * AiGeneratePanel.tsx
 *
 * Primary AI workflow generation panel for the runner.
 * Displayed as the default view when no workflow is loaded in the builder.
 * Features: description textarea, templates, context attachment,
 * advanced options, and Generate/Generate & Run actions.
 */

import React, { useState, useEffect, useCallback, useMemo } from "react";
import {
  Sparkles,
  Loader2,
  ChevronDown,
  ChevronRight,
  FileText,
  FolderOpen,
  Plus,
  Play,
  Info,
  Layers,
  GitCompare,
  Globe,
  TestTube2,
  Activity,
  Monitor,
  Rocket,
  ListOrdered,
  Plug,
  Palette,
  Paintbrush,
  X,
  Save,
  AlertCircle,
  CheckCircle2,
  Grid,
  Trash2,
  Check,
  Zap,
  type LucideIcon,
} from "lucide-react";
import { getAccentColors } from "@/design-system";
import {
  PROVIDER_OPTIONS,
  MODELS_BY_PROVIDER,
  MODEL_OVERRIDE_PHASES,
} from "@qontinui/workflow-utils";
import {
  GENERATION_TEMPLATES,
  type WorkflowGenerationTemplate,
} from "@/lib/workflow-generation-templates";
import { getApiBase, tracedFetch } from "@/lib/runner-api";
import { useGenerateData, type SavedPrompt } from "./useGenerateData";
import { useAdvancedOptions, PROVIDERS } from "./useAdvancedOptions";
import { useTemplatePopover } from "./useTemplatePopover";
import { instanceStorage } from "@/lib/instance-storage";
import { ActionResultLine } from "@/components/ui/ActionResultLine";
import { useDiscoveredSpecs } from "@/lib/ui-bridge/use-discovered-specs";
import {
  buildSpecWorkflow,
  type SpecConfig as BuildSpecConfig,
} from "@/lib/workflow-builder/buildSpecWorkflow";
import type { UnifiedWorkflow } from "../../types/unified-workflow";
import { createLogger } from "@/lib/logger";
import { invokeOperatorDoor } from "@/lib/operatorDoors";
import { describeThrown } from "@/lib/utils";

const log = createLogger("AiGeneratePanel");

// Icon lookup map for template icons
const TEMPLATE_ICONS: Record<string, LucideIcon> = {
  GitCompare,
  Globe,
  TestTube2,
  Activity,
  Monitor,
  Rocket,
  ListOrdered,
  Plug,
  Palette,
  Paintbrush,
};

// =============================================================================
// Types
// =============================================================================

export interface AiGeneratePanelProps {
  onCreateManually: () => void;
  onNavigateToActiveRuns: () => void;
  /** Load a deterministically-built spec workflow into the builder (no AI). */
  onLoadSpecWorkflow?: (workflow: UnifiedWorkflow) => void;
  /** Save and run a deterministically-built spec workflow (no AI). */
  onSaveAndRunSpecWorkflow?: (workflow: UnifiedWorkflow) => void;
}

// =============================================================================
// Auto-save generation prompts to prompt library
// =============================================================================

async function autoSaveGenerationPrompt(promptText: string): Promise<void> {
  try {
    const resp = await tracedFetch(`${getApiBase()}/prompts`);
    const json = await resp.json();
    const existing: SavedPrompt[] = json.data ?? [];
    const trimmed = promptText.trim();
    const isDuplicate = existing.some(
      (p) => p.category === "Generation" && p.content.trim() === trimmed,
    );
    if (isDuplicate) return;

    const name = trimmed.length > 60 ? trimmed.substring(0, 57) + "..." : trimmed;

    await tracedFetch(`${getApiBase()}/prompts`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        name,
        content: trimmed,
        category: "Generation",
        description: "",
        tags: ["auto-saved"],
      }),
    });
  } catch {
    // Best-effort, don't block user flow
  }
}

// =============================================================================
// AiGeneratePanel Component
// =============================================================================

export function AiGeneratePanel({
  onCreateManually,
  onNavigateToActiveRuns,
  onLoadSpecWorkflow,
  onSaveAndRunSpecWorkflow,
}: AiGeneratePanelProps) {
  const accentColors = getAccentColors("blue");

  // --- Custom hooks ---
  const {
    savedContexts,
    aiSettings,
    generationPrompts,
    contextsByScope,
    handleSaveAsTemplate,
    handleDeleteSavedTemplate,
    templateResult,
    refreshContexts,
  } = useGenerateData();

  const advanced = useAdvancedOptions(aiSettings);
  const {
    showAdvanced,
    setShowAdvanced,
    category,
    setCategory,
    tagsInput,
    setTagsInput,
    maxIterations,
    setMaxIterations,
    provider,
    setProvider,
    model,
    setModel,
    maxFixIterations,
    setMaxFixIterations,
    autoIncludeContexts,
    setAutoIncludeContexts,
    investigateCodebase,
    setInvestigateCodebase,
    includeDesignGuidance,
    setIncludeDesignGuidance,
    verificationDepth,
    setVerificationDepth,
    discoveryMode,
    setDiscoveryMode,
    generationModelOverrides,
    setGenerationModelOverrides,
    modelsForProvider,
    buildBaseRequest,
  } = advanced;

  const {
    showTemplates,
    setShowTemplates,
    isSavingTemplate,
    setIsSavingTemplate,
    templatePopoverRef,
  } = useTemplatePopover();

  // --- Spec selection state ---
  // Skip degenerate specs from the AI prompt context — their state machine
  // can't disambiguate states, so they waste tokens. Plan 04: validation is
  // null/undefined for clean specs, populated for dirty ones.
  const { specs: rawSpecs } = useDiscoveredSpecs();
  const allSpecs = useMemo(
    () =>
      rawSpecs.filter(
        (s) =>
          !s.validation ||
          (s.validation.degenerateStateIds.length === 0 &&
            s.validation.indistinguishableStatePairs.length === 0),
      ),
    [rawSpecs],
  );
  const [showSpecs, setShowSpecs] = useState(false);
  const [selectedSpecIds, setSelectedSpecIds] = useState<Set<string>>(new Set());
  const [selectedGroupIds, setSelectedGroupIds] = useState<Set<string>>(new Set());

  // Build a flat list of groups from selected specs for the group picker
  const availableGroups = useMemo(() => {
    const groups: {
      specId: string;
      groupId: string;
      groupName: string;
      category: string;
      assertionCount: number;
    }[] = [];
    for (const spec of allSpecs) {
      if (!selectedSpecIds.has(spec.specId)) continue;
      for (const group of spec.config.groups) {
        const enabledCount = group.assertions.filter((a) => a.enabled).length;
        if (enabledCount === 0) continue;
        groups.push({
          specId: spec.specId,
          groupId: group.id,
          groupName: group.name,
          category: group.category,
          assertionCount: enabledCount,
        });
      }
    }
    return groups;
  }, [allSpecs, selectedSpecIds]);

  // When spec selection changes, auto-select all groups from newly added specs
  const handleToggleSpec = useCallback(
    (specId: string) => {
      setSelectedSpecIds((prev) => {
        const next = new Set(prev);
        if (next.has(specId)) {
          next.delete(specId);
          // Remove groups belonging to this spec
          const spec = allSpecs.find((s) => s.specId === specId);
          if (spec) {
            setSelectedGroupIds((gPrev) => {
              const gNext = new Set(gPrev);
              for (const g of spec.config.groups) gNext.delete(g.id);
              return gNext;
            });
          }
        } else {
          next.add(specId);
          // Auto-select all enabled groups from this spec
          const spec = allSpecs.find((s) => s.specId === specId);
          if (spec) {
            setSelectedGroupIds((gPrev) => {
              const gNext = new Set(gPrev);
              for (const g of spec.config.groups) {
                if (g.assertions.some((a) => a.enabled)) gNext.add(g.id);
              }
              return gNext;
            });
          }
        }
        return next;
      });
    },
    [allSpecs],
  );

  const handleToggleGroup = useCallback((groupId: string) => {
    setSelectedGroupIds((prev) => {
      const next = new Set(prev);
      if (next.has(groupId)) next.delete(groupId);
      else next.add(groupId);
      return next;
    });
  }, []);

  const hasSpecsSelected = selectedGroupIds.size > 0;

  // Build the combined SpecConfig from all selected specs/groups for the deterministic builder
  const buildCombinedSpecConfig = useCallback((): BuildSpecConfig | null => {
    if (!hasSpecsSelected) return null;

    const allGroups: BuildSpecConfig["groups"] = [];
    for (const spec of allSpecs) {
      if (!selectedSpecIds.has(spec.specId)) continue;
      for (const group of spec.config.groups) {
        if (!selectedGroupIds.has(group.id)) continue;
        allGroups.push(group as unknown as BuildSpecConfig["groups"][number]);
      }
    }
    if (allGroups.length === 0) return null;

    return {
      version: "1.0.0",
      description: "Combined spec from registry selection",
      groups: allGroups,
    };
  }, [allSpecs, selectedSpecIds, selectedGroupIds, hasSpecsSelected]);

  // --- Batch mode state ---
  const [batchMode, setBatchMode] = useState(false);
  const [batchEntries, setBatchEntries] = useState<{ id: string; title: string; prompt: string }[]>(
    () => Array.from({ length: 12 }, () => ({ id: crypto.randomUUID(), title: "", prompt: "" })),
  );

  const addBatchEntry = useCallback(() => {
    setBatchEntries((prev) => [...prev, { id: crypto.randomUUID(), title: "", prompt: "" }]);
  }, []);

  const removeBatchEntry = useCallback((id: string) => {
    setBatchEntries((prev) => (prev.length <= 1 ? prev : prev.filter((e) => e.id !== id)));
  }, []);

  const updateBatchEntry = useCallback((id: string, field: "title" | "prompt", value: string) => {
    setBatchEntries((prev) => prev.map((e) => (e.id === id ? { ...e, [field]: value } : e)));
  }, []);

  // --- Remaining local state ---
  // Hydrate from storage in the initializer so we don't need a sync setState
  // in an effect body. instanceStorage.getItem is a one-shot synchronous read.
  const [description, setDescription] = useState<string>(() => {
    try {
      return instanceStorage.getItem("generate-workflow-prompt") ?? "";
    } catch {
      return "";
    }
  });
  const [selectedContextIds, setSelectedContextIds] = useState<string[]>([]);
  const [inlineContext, setInlineContext] = useState("");
  const [filePath, setFilePath] = useState("");
  const [isImportingFile, setIsImportingFile] = useState(false);
  const [submittingAction, setSubmittingAction] = useState<"generate" | "generate-and-run" | null>(
    null,
  );
  const [error, setError] = useState<string | null>(null);
  const [importFeedback, setImportFeedback] = useState<{
    type: "success" | "error";
    message: string;
  } | null>(null);
  const [showContext, setShowContext] = useState(false);
  const [contextTab, setContextTab] = useState<"saved" | "custom" | "file">("saved");

  // Persist prompt to storage on change
  useEffect(() => {
    instanceStorage.setItem("generate-workflow-prompt", description);
  }, [description]);

  const handleContextToggle = useCallback((contextId: string) => {
    setSelectedContextIds((prev) =>
      prev.includes(contextId) ? prev.filter((id) => id !== contextId) : [...prev, contextId],
    );
  }, []);

  const handleApplyTemplate = useCallback(
    (template: WorkflowGenerationTemplate) => {
      setDescription(template.content);
      if (template.advancedDefaults) {
        const d = template.advancedDefaults;
        if (d.discoveryMode) setDiscoveryMode(d.discoveryMode);
        if (d.category) setCategory(d.category);
        if (d.tags) setTagsInput(d.tags);
        if (d.includeDesignGuidance !== undefined)
          setIncludeDesignGuidance(d.includeDesignGuidance);
        setShowAdvanced(true);
      }
      setShowTemplates(false);
    },
    [
      setDiscoveryMode,
      setCategory,
      setTagsInput,
      setIncludeDesignGuidance,
      setShowAdvanced,
      setShowTemplates,
    ],
  );

  const handleImportFile = async () => {
    if (!filePath.trim()) return;
    setIsImportingFile(true);
    setImportFeedback(null);
    try {
      const importResp = await tracedFetch(`${getApiBase()}/contexts/user/from-file`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ file_path: filePath.trim() }),
      });
      const importJson = await importResp.json();
      if (!importResp.ok || !importJson.success) {
        throw new Error(importJson.error || "Import failed");
      }
      setFilePath("");
      setImportFeedback({ type: "success", message: "Context imported successfully" });
      // Refresh contexts list
      refreshContexts();
      // Auto-dismiss success after 3s
      setTimeout(() => setImportFeedback(null), 3000);
    } catch (err) {
      const msg = describeThrown(err, "Failed to import file");
      setImportFeedback({ type: "error", message: msg });
    } finally {
      setIsImportingFile(false);
    }
  };

  /** Build a single request (non-batch or fallback). */
  const buildGenerateRequest = useCallback(() => {
    const base = buildBaseRequest({ selectedContextIds, inlineContext });
    return { ...base, description: description.trim() };
  }, [buildBaseRequest, description, selectedContextIds, inlineContext]);

  const canGenerate = batchMode
    ? batchEntries.some((e) => e.prompt.trim())
    : !!description.trim() || hasSpecsSelected;

  /** The generate-async door's JSON body: the enveloped or the bare shape. */
  type GenerateAsyncBody = {
    error?: string;
    task_run_id?: string;
    data?: { task_run_id?: string };
  };

  /** Fire a single generate-async request and return the task_run_id. */
  const fireGenerateRequest = async (request: Record<string, unknown>): Promise<string> => {
    // As an OPERATOR (the Tauri twin of POST /unified-workflows/generate-async),
    // which coord's device drain never defers.
    const reply = await invokeOperatorDoor<GenerateAsyncBody>(
      "operator_generate_unified_workflow_async",
      { request },
    );
    const json = reply.body;
    if (!reply.ok) {
      throw new Error(json.error || `HTTP ${reply.status}`);
    }
    const data = json.data ?? json;
    return data.task_run_id as string;
  };

  /** Build a generate request for a single batch entry. */
  const buildBatchEntryRequest = useCallback(
    (entry: { title: string; prompt: string }) => {
      const base = buildBaseRequest({ selectedContextIds, inlineContext });
      const fullDescription = entry.title.trim()
        ? `## ${entry.title.trim()}\n\n${entry.prompt.trim()}`
        : entry.prompt.trim();
      return { ...base, description: fullDescription };
    },
    [buildBaseRequest, selectedContextIds, inlineContext],
  );

  const handleGenerate = async () => {
    if (!canGenerate) return;
    setSubmittingAction("generate");
    setError(null);
    try {
      if (batchMode) {
        // Batch mode: fire all non-empty prompts in parallel
        const validEntries = batchEntries.filter((e) => e.prompt.trim());
        const results = await Promise.allSettled(
          validEntries.map((entry) => fireGenerateRequest(buildBatchEntryRequest(entry))),
        );
        const succeeded = results.filter((r) => r.status === "fulfilled");
        const failed = results.filter((r) => r.status === "rejected");
        log.debug("Batch generation:", succeeded.length, "started,", failed.length, "failed");
        if (failed.length > 0 && succeeded.length === 0) {
          const reason =
            failed[0].status === "rejected"
              ? (failed[0] as PromiseRejectedResult).reason
              : "Unknown error";
          throw reason instanceof Error ? reason : new Error(String(reason));
        }
        if (failed.length > 0) {
          setError(
            `${succeeded.length} of ${validEntries.length} workflows started. ${failed.length} failed.`,
          );
        }
        for (const entry of validEntries) {
          autoSaveGenerationPrompt(entry.prompt); // fire-and-forget
        }
        if (generationModelOverrides && Object.keys(generationModelOverrides).length > 0) {
          instanceStorage.setJSON("last-generation-model-overrides", generationModelOverrides);
        }
        onNavigateToActiveRuns();
        return;
      }
      // Specs selected → deterministic builder (instant, loads into builder)
      if (hasSpecsSelected && onLoadSpecWorkflow) {
        const specConfig = buildCombinedSpecConfig();
        if (specConfig) {
          const workflow = buildSpecWorkflow({
            specConfig,
            additionalInstructions: description.trim() || undefined,
            maxIterations: maxIterations ? parseInt(maxIterations, 10) : 3,
            elementSource: "control",
          });
          log.debug(
            "Spec workflow built deterministically:",
            workflow.name,
            "—",
            workflow.verificationSteps.length,
            "verification steps",
          );
          onLoadSpecWorkflow(workflow);
          return;
        }
      }
      // No specs selected → AI generation
      const taskRunId = await fireGenerateRequest(buildGenerateRequest());
      log.debug("Generation started:", taskRunId);
      if (description.trim()) {
        autoSaveGenerationPrompt(description); // fire-and-forget
      }
      // Persist generation overrides for "Copy from Last Generation" in workflow builder
      if (generationModelOverrides && Object.keys(generationModelOverrides).length > 0) {
        instanceStorage.setJSON("last-generation-model-overrides", generationModelOverrides);
      }
      onNavigateToActiveRuns();
    } catch (err) {
      const msg = describeThrown(err, "Failed to start workflow generation");
      setError(msg);
      console.error("[AiGeneratePanel] Generation failed:", err);
    } finally {
      setSubmittingAction(null);
    }
  };

  const handleGenerateAndRun = async () => {
    if (!canGenerate) return;
    setSubmittingAction("generate-and-run");
    setError(null);
    try {
      if (batchMode) {
        // Batch mode: fire all non-empty prompts with auto_run in parallel
        const validEntries = batchEntries.filter((e) => e.prompt.trim());
        const results = await Promise.allSettled(
          validEntries.map((entry) =>
            fireGenerateRequest({ ...buildBatchEntryRequest(entry), auto_run: true }),
          ),
        );
        const succeeded = results.filter((r) => r.status === "fulfilled");
        const failed = results.filter((r) => r.status === "rejected");
        log.debug("Batch Generate & Run:", succeeded.length, "started,", failed.length, "failed");
        if (failed.length > 0 && succeeded.length === 0) {
          const reason =
            failed[0].status === "rejected"
              ? (failed[0] as PromiseRejectedResult).reason
              : "Unknown error";
          throw reason instanceof Error ? reason : new Error(String(reason));
        }
        if (failed.length > 0) {
          setError(
            `${succeeded.length} of ${validEntries.length} workflows started. ${failed.length} failed.`,
          );
        }
        for (const entry of validEntries) {
          autoSaveGenerationPrompt(entry.prompt);
        }
        if (generationModelOverrides && Object.keys(generationModelOverrides).length > 0) {
          instanceStorage.setJSON("last-generation-model-overrides", generationModelOverrides);
        }
        onNavigateToActiveRuns();
        return;
      }
      // Specs selected → deterministic builder + execute inline
      if (hasSpecsSelected && onSaveAndRunSpecWorkflow) {
        const specConfig = buildCombinedSpecConfig();
        if (specConfig) {
          const workflow = buildSpecWorkflow({
            specConfig,
            additionalInstructions: description.trim() || undefined,
            maxIterations: maxIterations ? parseInt(maxIterations, 10) : 3,
            elementSource: "control",
          });
          log.debug(
            "Spec workflow built + run:",
            workflow.name,
            "—",
            workflow.verificationSteps.length,
            "verification steps",
          );
          onSaveAndRunSpecWorkflow(workflow);
          return;
        }
      }
      // No specs selected → AI generation + auto_run
      const request = { ...buildGenerateRequest(), auto_run: true };
      const taskRunId = await fireGenerateRequest(request);
      log.debug("Generate & Run started:", taskRunId);
      if (description.trim()) {
        autoSaveGenerationPrompt(description); // fire-and-forget
      }
      // Persist generation overrides for "Copy from Last Generation" in workflow builder
      if (generationModelOverrides && Object.keys(generationModelOverrides).length > 0) {
        instanceStorage.setJSON("last-generation-model-overrides", generationModelOverrides);
      }
      onNavigateToActiveRuns();
    } catch (err) {
      const msg = describeThrown(err, "Failed to start workflow generation");
      setError(msg);
      console.error("[AiGeneratePanel] Generate & Run failed:", err);
    } finally {
      setSubmittingAction(null);
    }
  };

  return (
    <div className="flex flex-col h-full">
      {/* Header */}
      <div className="flex items-center justify-between px-4 py-2.5 border-b border-zinc-800 bg-zinc-900/50 shrink-0">
        <div className="flex items-center gap-2">
          <Sparkles className="w-4 h-4 text-amber-400" />
          <h2 className="text-sm font-semibold text-zinc-200">Generate Workflow with AI</h2>
        </div>
        <div className="flex items-center gap-2">
          <button
            onClick={() => setBatchMode(!batchMode)}
            disabled={submittingAction !== null}
            className={`flex items-center gap-1 h-7 px-2 text-xs rounded transition-colors disabled:opacity-50 disabled:cursor-not-allowed ${
              batchMode
                ? "text-blue-400 bg-blue-500/10 hover:bg-blue-500/20"
                : "text-zinc-400 hover:text-zinc-200 hover:bg-zinc-800"
            }`}
            title="Toggle batch mode to create multiple workflows at once"
          >
            <Grid className="w-3 h-3" />
            Batch
          </button>
          <button
            onClick={onCreateManually}
            disabled={submittingAction !== null}
            className="flex items-center gap-1 h-7 px-2 text-xs text-zinc-400 hover:text-zinc-200 rounded hover:bg-zinc-800 transition-colors disabled:opacity-50 disabled:cursor-not-allowed"
          >
            <Plus className="w-3 h-3" />
            Create Manually
          </button>
        </div>
      </div>

      {/* Content - Two column layout */}
      <div className="flex-1 overflow-y-auto">
        <div className="flex gap-6 px-6 py-6 h-full">
          {/* Left column - Prompt */}
          <div className="flex-1 flex flex-col min-w-0 space-y-2">
            {batchMode ? (
              /* ---- Batch mode: grid of title+prompt cards ---- */
              <>
                <div className="flex items-center justify-between">
                  <label className="text-sm text-zinc-300">
                    Batch Generate — {batchEntries.filter((e) => e.prompt.trim()).length} of{" "}
                    {batchEntries.length} prompts filled
                  </label>
                  <button
                    onClick={addBatchEntry}
                    className="flex items-center gap-1 h-6 px-2 text-xs text-zinc-400 hover:text-zinc-200 rounded hover:bg-zinc-800 transition-colors"
                  >
                    <Plus className="w-3 h-3" />
                    Add
                  </button>
                </div>
                <div className="flex-1 overflow-y-auto grid grid-cols-2 gap-3 auto-rows-min content-start pr-1">
                  {batchEntries.map((entry, idx) => (
                    <div
                      key={entry.id}
                      className="flex flex-col gap-1.5 p-3 bg-zinc-800/60 border border-zinc-700 rounded-lg group"
                    >
                      <div className="flex items-center gap-2">
                        <span className="text-[10px] font-semibold text-zinc-500 uppercase shrink-0">
                          #{idx + 1}
                        </span>
                        <input
                          type="text"
                          placeholder="Workflow title (optional)"
                          value={entry.title}
                          onChange={(e) => updateBatchEntry(entry.id, "title", e.target.value)}
                          className="flex-1 min-w-0 px-2 py-1 bg-zinc-900/50 border border-zinc-700/50 rounded text-zinc-200 text-xs focus:outline-hidden focus:ring-1 focus:ring-blue-500/50"
                        />
                        <button
                          onClick={() => removeBatchEntry(entry.id)}
                          disabled={batchEntries.length <= 1}
                          className="shrink-0 p-0.5 rounded text-zinc-600 hover:text-red-400 hover:bg-red-500/10 opacity-0 group-hover:opacity-100 transition-all disabled:opacity-0 disabled:cursor-not-allowed"
                          title="Remove entry"
                        >
                          <Trash2 className="w-3 h-3" />
                        </button>
                      </div>
                      <textarea
                        placeholder="Describe what this workflow should do..."
                        value={entry.prompt}
                        onChange={(e) => updateBatchEntry(entry.id, "prompt", e.target.value)}
                        rows={6}
                        className="w-full px-2 py-1.5 bg-zinc-900/50 border border-zinc-700/50 rounded text-zinc-200 text-xs resize-none focus:outline-hidden focus:ring-1 focus:ring-blue-500/50"
                      />
                    </div>
                  ))}
                </div>
              </>
            ) : (
              /* ---- Single mode: original textarea ---- */
              <>
                <div className="flex items-center justify-between">
                  <label htmlFor="generate-description" className="text-sm text-zinc-300">
                    What should the workflow do?
                  </label>
                  {/* Template Picker */}
                  <div className="relative" ref={templatePopoverRef}>
                    <button
                      onClick={() => setShowTemplates(!showTemplates)}
                      className="flex items-center gap-1 h-6 px-2 text-xs text-zinc-400 hover:text-zinc-200 rounded hover:bg-zinc-800 transition-colors"
                    >
                      <Layers className="w-3 h-3" />
                      Templates
                    </button>
                    {showTemplates && (
                      <div className="absolute right-0 top-full mt-1 z-50 w-80 bg-zinc-800 border border-zinc-700 rounded-lg shadow-xl overflow-hidden">
                        <div className="max-h-[400px] overflow-y-auto">
                          {/* Built-in templates */}
                          <div className="px-3 py-1.5 text-[10px] font-semibold uppercase tracking-wider text-zinc-500 bg-zinc-900/50 border-b border-zinc-700">
                            Built-in
                          </div>
                          {GENERATION_TEMPLATES.map((template) => {
                            const IconComponent = TEMPLATE_ICONS[template.icon] || Layers;
                            return (
                              <button
                                key={template.id}
                                className="w-full text-left px-3 py-2 text-sm hover:bg-zinc-700/50 border-b border-zinc-700/50 last:border-0"
                                onClick={() => handleApplyTemplate(template)}
                              >
                                <div className="flex items-center gap-1.5 font-medium text-xs text-zinc-200">
                                  <IconComponent className="w-3 h-3 text-zinc-400 shrink-0" />
                                  {template.name}
                                </div>
                                <div className="text-xs text-zinc-500 mt-0.5 line-clamp-2">
                                  {template.description}
                                </div>
                              </button>
                            );
                          })}

                          {/* Saved templates */}
                          {generationPrompts.length > 0 && (
                            <>
                              <div className="px-3 py-1.5 text-[10px] font-semibold uppercase tracking-wider text-zinc-500 bg-zinc-900/50 border-b border-zinc-700">
                                My Templates ({generationPrompts.length})
                              </div>
                              {generationPrompts.map((prompt) => (
                                <button
                                  key={prompt.id}
                                  className="w-full text-left px-3 py-2 text-sm hover:bg-zinc-700/50 border-b border-zinc-700/50 last:border-0 group"
                                  onClick={() => {
                                    setDescription(prompt.content);
                                    setShowTemplates(false);
                                  }}
                                >
                                  <div className="flex items-center justify-between gap-2">
                                    <div className="font-medium text-xs text-zinc-200 truncate min-w-0">
                                      {prompt.name}
                                    </div>
                                    <button
                                      className="shrink-0 p-0.5 rounded hover:bg-red-500/20 text-zinc-500 hover:text-red-400 opacity-0 group-hover:opacity-100 transition-opacity"
                                      onClick={(e) => handleDeleteSavedTemplate(prompt, e)}
                                      title="Delete template"
                                    >
                                      <X className="w-3 h-3" />
                                    </button>
                                  </div>
                                  <div className="text-xs text-zinc-500 mt-0.5 line-clamp-2">
                                    {prompt.content.substring(0, 120)}
                                    {prompt.content.length > 120 && "..."}
                                  </div>
                                </button>
                              ))}
                            </>
                          )}

                          {/* Save current as template */}
                          <div className="border-t border-zinc-700">
                            <button
                              className="w-full text-left px-3 py-2 text-xs hover:bg-zinc-700/50 disabled:opacity-40 disabled:cursor-not-allowed flex items-center gap-1.5 text-zinc-400 hover:text-zinc-200"
                              disabled={!description.trim() || isSavingTemplate}
                              onClick={async () => {
                                setIsSavingTemplate(true);
                                try {
                                  await handleSaveAsTemplate(description);
                                } finally {
                                  setIsSavingTemplate(false);
                                }
                              }}
                            >
                              {isSavingTemplate ? (
                                <Loader2 className="w-3 h-3 animate-spin shrink-0" />
                              ) : (
                                <Save className="w-3 h-3 shrink-0" />
                              )}
                              Save Current as Template
                            </button>
                          </div>
                        </div>
                      </div>
                    )}
                  </div>
                </div>
                <textarea
                  id="generate-description"
                  className="w-full flex-1 px-3 py-2 bg-zinc-800 border border-zinc-700 rounded-md text-zinc-200 text-sm min-h-[200px] resize-none focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                  placeholder="e.g., Run TypeScript type checking on the web frontend and fix any errors\ne.g., Check the runner API health, then verify UI Bridge elements are registered\ne.g., Run pytest with coverage and fix failing tests"
                  value={description}
                  onChange={(e) => setDescription(e.target.value)}
                  autoFocus
                />
              </>
            )}
          </div>

          {/* Right column - Context, Advanced Options */}
          <div className="w-96 shrink-0 space-y-5 overflow-y-auto">
            {batchMode && (
              <div className="flex items-center gap-2 px-3 py-2 bg-blue-500/10 border border-blue-500/20 rounded-md text-xs text-blue-400">
                <Info className="w-3.5 h-3.5 shrink-0" />
                These settings apply to all {batchEntries.length} workflows
              </div>
            )}
            {/* Context Section */}
            <div className="space-y-1">
              <button
                type="button"
                onClick={() => setShowContext(!showContext)}
                className="flex items-center gap-2 text-sm text-zinc-400 hover:text-zinc-200 transition-colors"
              >
                {showContext ? (
                  <ChevronDown className="w-4 h-4" />
                ) : (
                  <ChevronRight className="w-4 h-4" />
                )}
                <FileText className="w-4 h-4" />
                Attach Context
                {selectedContextIds.length > 0 && (
                  <span className="text-xs ml-1 px-1.5 py-0.5 rounded bg-zinc-700 text-zinc-300">
                    {selectedContextIds.length}
                  </span>
                )}
              </button>
              {showContext && (
                <div className="mt-3 space-y-3">
                  {/* Tab buttons */}
                  <div className="flex gap-1 p-0.5 bg-zinc-800 rounded-md border border-zinc-700 w-fit">
                    {(["saved", "custom", "file"] as const).map((tab) => (
                      <button
                        key={tab}
                        onClick={() => setContextTab(tab)}
                        className={`px-3 py-1 text-xs rounded transition-colors ${
                          contextTab === tab
                            ? "bg-zinc-700 text-zinc-200"
                            : "text-zinc-400 hover:text-zinc-200"
                        }`}
                      >
                        {tab === "saved"
                          ? "Saved Contexts"
                          : tab === "custom"
                            ? "Custom Text"
                            : "Import File"}
                      </button>
                    ))}
                  </div>

                  {contextTab === "saved" && (
                    <>
                      {savedContexts.length === 0 ? (
                        <p className="text-xs text-zinc-500 py-2">
                          No saved contexts. Create one in the Contexts tab or import a file.
                        </p>
                      ) : (
                        <div className="max-h-[240px] overflow-y-auto space-y-1 pr-1">
                          {Object.entries(contextsByScope).map(([scope, contexts]) => (
                            <div key={scope}>
                              <p className="text-xs text-zinc-500 uppercase tracking-wider mb-1">
                                {scope}
                              </p>
                              {contexts.map((ctx) => (
                                <label
                                  key={ctx.id}
                                  className="flex items-start gap-2 p-1.5 rounded hover:bg-zinc-800/50 cursor-pointer"
                                >
                                  <input
                                    type="checkbox"
                                    checked={selectedContextIds.includes(ctx.id)}
                                    onChange={() => handleContextToggle(ctx.id)}
                                    className="mt-0.5 w-4 h-4 rounded border-zinc-600 bg-zinc-800"
                                  />
                                  <div className="min-w-0">
                                    <span className="text-sm text-zinc-300 block truncate">
                                      {ctx.name}
                                    </span>
                                    {ctx.category && (
                                      <span className="text-[10px] px-1.5 py-0.5 rounded border border-zinc-600 text-zinc-400 mt-0.5 inline-block">
                                        {ctx.category}
                                      </span>
                                    )}
                                  </div>
                                </label>
                              ))}
                            </div>
                          ))}
                        </div>
                      )}
                    </>
                  )}

                  {contextTab === "custom" && (
                    <textarea
                      className="w-full min-h-[100px] px-3 py-2 bg-zinc-800 border border-zinc-700 rounded-md text-zinc-200 text-xs font-mono resize-none focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                      placeholder="Paste additional context here (e.g., CLAUDE.md content, project notes, API docs)..."
                      value={inlineContext}
                      onChange={(e) => setInlineContext(e.target.value)}
                    />
                  )}

                  {contextTab === "file" && (
                    <div className="space-y-2">
                      <p className="text-xs text-zinc-500">
                        Import a file (e.g., CLAUDE.md, GEMINI.md) as a saved context for reuse.
                      </p>
                      <div className="flex gap-2">
                        <input
                          className="flex-1 px-3 py-2 bg-zinc-800 border border-zinc-700 rounded-md text-zinc-200 text-sm focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                          placeholder="C:\path\to\CLAUDE.md"
                          value={filePath}
                          onChange={(e) => setFilePath(e.target.value)}
                          disabled={isImportingFile}
                        />
                        <button
                          onClick={handleImportFile}
                          disabled={!filePath.trim() || isImportingFile}
                          className="flex items-center gap-1 px-3 py-2 text-sm rounded border border-zinc-600 bg-zinc-700/50 hover:bg-zinc-700 text-zinc-300 disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
                        >
                          {isImportingFile ? (
                            <Loader2 className="w-4 h-4 animate-spin" />
                          ) : (
                            <FolderOpen className="w-4 h-4" />
                          )}
                          Import
                        </button>
                      </div>
                      {importFeedback && (
                        <div
                          className={`flex items-center gap-2 p-2 rounded text-xs ${
                            importFeedback.type === "success"
                              ? "bg-green-500/10 border border-green-500/30 text-green-400"
                              : "bg-red-500/10 border border-red-500/30 text-red-400"
                          }`}
                        >
                          {importFeedback.type === "success" ? (
                            <CheckCircle2 className="w-3.5 h-3.5 shrink-0" />
                          ) : (
                            <AlertCircle className="w-3.5 h-3.5 shrink-0" />
                          )}
                          {importFeedback.message}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              )}
            </div>

            {/* Spec Selection */}
            <div className="space-y-1">
              <button
                type="button"
                onClick={() => setShowSpecs(!showSpecs)}
                className="flex items-center gap-2 text-sm text-zinc-400 hover:text-zinc-200 transition-colors"
              >
                {showSpecs ? (
                  <ChevronDown className="w-4 h-4" />
                ) : (
                  <ChevronRight className="w-4 h-4" />
                )}
                <Zap className="w-4 h-4" />
                Spec Verification
                {hasSpecsSelected && (
                  <span className="text-xs ml-1 px-1.5 py-0.5 rounded bg-emerald-500/20 text-emerald-400">
                    {selectedGroupIds.size} groups
                  </span>
                )}
              </button>
              {showSpecs && (
                <div className="mt-3 space-y-3">
                  <p className="text-[11px] text-zinc-500">
                    Select specs to use the deterministic builder instead of AI generation. Instant,
                    no tokens used.
                  </p>

                  {/* Spec list grouped by app */}
                  <div className="max-h-[300px] overflow-y-auto space-y-3 pr-1">
                    {(["Qontinui Runner", "Qontinui Web"] as const).map((appName) => {
                      const appSpecs = allSpecs.filter((s) => s.appName === appName);
                      if (appSpecs.length === 0) return null;
                      return (
                        <div key={appName}>
                          <p className="text-xs text-zinc-500 uppercase tracking-wider mb-1.5">
                            {appName} ({appSpecs.length})
                          </p>
                          <div className="space-y-0.5">
                            {appSpecs.map((spec) => {
                              const isSelected = selectedSpecIds.has(spec.specId);
                              const groupCount = spec.config.groups.filter((g) =>
                                g.assertions.some((a) => a.enabled),
                              ).length;
                              return (
                                <button
                                  key={spec.specId}
                                  onClick={() => handleToggleSpec(spec.specId)}
                                  className={`w-full flex items-center gap-2 px-2 py-1.5 rounded text-left text-xs transition-colors ${
                                    isSelected
                                      ? "bg-emerald-500/10 text-emerald-300"
                                      : "text-zinc-400 hover:text-zinc-200 hover:bg-zinc-800/50"
                                  }`}
                                >
                                  <div
                                    className={`shrink-0 w-4 h-4 rounded border flex items-center justify-center ${
                                      isSelected
                                        ? "border-emerald-500 bg-emerald-500/20 text-emerald-400"
                                        : "border-zinc-600 bg-zinc-800"
                                    }`}
                                  >
                                    {isSelected && <Check className="w-2.5 h-2.5" />}
                                  </div>
                                  <span className="truncate flex-1">{spec.specId}</span>
                                  <span className="text-[10px] text-zinc-500 shrink-0">
                                    {groupCount}g
                                  </span>
                                </button>
                              );
                            })}
                          </div>
                        </div>
                      );
                    })}
                  </div>

                  {/* Group fine-tuning when specs are selected */}
                  {availableGroups.length > 0 && (
                    <div className="border-t border-zinc-700 pt-2">
                      <div className="flex items-center justify-between mb-1.5">
                        <span className="text-xs text-zinc-400">
                          Groups ({selectedGroupIds.size}/{availableGroups.length})
                        </span>
                        <div className="flex gap-1">
                          <button
                            onClick={() =>
                              setSelectedGroupIds(new Set(availableGroups.map((g) => g.groupId)))
                            }
                            className="text-[10px] px-1.5 py-0.5 text-zinc-400 hover:text-zinc-200 rounded hover:bg-zinc-800"
                          >
                            All
                          </button>
                          <button
                            onClick={() => setSelectedGroupIds(new Set())}
                            className="text-[10px] px-1.5 py-0.5 text-zinc-400 hover:text-zinc-200 rounded hover:bg-zinc-800"
                          >
                            None
                          </button>
                        </div>
                      </div>
                      <div className="max-h-[160px] overflow-y-auto space-y-0.5 pr-1">
                        {availableGroups.map((g) => {
                          const isSelected = selectedGroupIds.has(g.groupId);
                          return (
                            <button
                              key={g.groupId}
                              onClick={() => handleToggleGroup(g.groupId)}
                              className={`w-full flex items-center gap-2 px-2 py-1 rounded text-left text-[11px] transition-colors ${
                                isSelected
                                  ? "bg-emerald-500/5 text-zinc-300"
                                  : "text-zinc-500 hover:text-zinc-300 hover:bg-zinc-800/30"
                              }`}
                            >
                              <div
                                className={`shrink-0 w-3.5 h-3.5 rounded border flex items-center justify-center ${
                                  isSelected
                                    ? "border-emerald-500/60 bg-emerald-500/15 text-emerald-400"
                                    : "border-zinc-600 bg-zinc-800"
                                }`}
                              >
                                {isSelected && <Check className="w-2 h-2" />}
                              </div>
                              <span className="truncate flex-1">{g.groupName}</span>
                              <span className="text-[10px] text-zinc-600 shrink-0">
                                {g.assertionCount}
                              </span>
                            </button>
                          );
                        })}
                      </div>
                    </div>
                  )}
                </div>
              )}
            </div>

            {/* Advanced Options */}
            <div className="space-y-1">
              <button
                type="button"
                onClick={() => setShowAdvanced(!showAdvanced)}
                className="flex items-center gap-2 text-sm text-zinc-400 hover:text-zinc-200 transition-colors"
              >
                {showAdvanced ? (
                  <ChevronDown className="w-4 h-4" />
                ) : (
                  <ChevronRight className="w-4 h-4" />
                )}
                Advanced Options
              </button>
              {showAdvanced && (
                <div className="mt-3 space-y-3 pl-1">
                  <div className="grid grid-cols-2 gap-3">
                    <div className="space-y-1">
                      <label htmlFor="generate-category" className="text-xs text-zinc-400">
                        Category
                      </label>
                      <input
                        id="generate-category"
                        className="w-full px-3 py-1.5 bg-zinc-800 border border-zinc-700 text-zinc-200 text-sm h-8 rounded-md focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                        placeholder="e.g., testing, deployment"
                        value={category}
                        onChange={(e) => setCategory(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1">
                      <label htmlFor="generate-tags" className="text-xs text-zinc-400">
                        Tags (comma-separated)
                      </label>
                      <input
                        id="generate-tags"
                        className="w-full px-3 py-1.5 bg-zinc-800 border border-zinc-700 text-zinc-200 text-sm h-8 rounded-md focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                        placeholder="e.g., python, lint"
                        value={tagsInput}
                        onChange={(e) => setTagsInput(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1">
                      <label htmlFor="generate-max-iterations" className="text-xs text-zinc-400">
                        Max Iterations
                      </label>
                      <input
                        id="generate-max-iterations"
                        type="number"
                        className="w-full px-3 py-1.5 bg-zinc-800 border border-zinc-700 text-zinc-200 text-sm h-8 rounded-md focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                        placeholder="10"
                        value={maxIterations}
                        onChange={(e) => setMaxIterations(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1">
                      <label htmlFor="generate-provider" className="text-xs text-zinc-400">
                        AI Provider
                      </label>
                      <select
                        id="generate-provider"
                        value={provider}
                        onChange={(e) => {
                          setProvider(e.target.value);
                          setModel(""); // Reset model when provider changes
                        }}
                        className="w-full px-3 py-1.5 bg-zinc-800 border border-zinc-700 text-zinc-200 text-sm h-8 rounded-md focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                      >
                        <option value="">Default (from Settings)</option>
                        {PROVIDERS.map((p) => (
                          <option key={p.value} value={p.value}>
                            {p.label}
                          </option>
                        ))}
                      </select>
                    </div>
                    <div className="space-y-1">
                      <label htmlFor="generate-model" className="text-xs text-zinc-400">
                        Model
                      </label>
                      <select
                        id="generate-model"
                        value={model}
                        onChange={(e) => setModel(e.target.value)}
                        className="w-full px-3 py-1.5 bg-zinc-800 border border-zinc-700 text-zinc-200 text-sm h-8 rounded-md focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                      >
                        <option value="">Default (from Settings)</option>
                        {modelsForProvider.map((m) => (
                          <option key={m.value} value={m.value}>
                            {m.label}
                          </option>
                        ))}
                      </select>
                    </div>
                    <div className="space-y-1">
                      <label
                        htmlFor="generate-max-fix-iterations"
                        className="text-xs text-zinc-400 flex items-center gap-1"
                      >
                        Verification Rounds
                        <span className="relative group">
                          <Info className="w-3 h-3 text-zinc-500 cursor-help" />
                          <span className="absolute bottom-full left-1/2 -translate-x-1/2 mb-1 hidden group-hover:block w-48 p-2 bg-zinc-700 border border-zinc-600 rounded text-[10px] text-zinc-300 z-50 shadow-lg">
                            After generating, the AI reviews the workflow for errors and fixes them.
                            Each round is one review-and-fix pass. Set to 0 to skip verification.
                          </span>
                        </span>
                      </label>
                      <input
                        id="generate-max-fix-iterations"
                        type="number"
                        className="w-full px-3 py-1.5 bg-zinc-800 border border-zinc-700 text-zinc-200 text-sm h-8 rounded-md focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                        placeholder="3"
                        value={maxFixIterations}
                        onChange={(e) => setMaxFixIterations(e.target.value)}
                      />
                    </div>
                    <div className="space-y-1">
                      <label
                        htmlFor="generate-discovery-mode"
                        className="text-xs text-zinc-400 flex items-center gap-1"
                      >
                        Discovery
                        <span className="relative group">
                          <Info className="w-3 h-3 text-zinc-500 cursor-help" />
                          <span className="absolute bottom-full left-1/2 -translate-x-1/2 mb-1 hidden group-hover:block w-52 p-2 bg-zinc-700 border border-zinc-600 rounded text-[10px] text-zinc-300 z-50 shadow-lg">
                            Pre-generation system scan. Auto = only matching keywords. Enabled = all
                            tools. Disabled = skip.
                          </span>
                        </span>
                      </label>
                      <select
                        id="generate-discovery-mode"
                        value={discoveryMode}
                        onChange={(e) =>
                          setDiscoveryMode(e.target.value as "auto" | "enabled" | "disabled")
                        }
                        className="w-full px-3 py-1.5 bg-zinc-800 border border-zinc-700 text-zinc-200 text-sm h-8 rounded-md focus:outline-hidden focus:ring-2 focus:ring-blue-500/50"
                      >
                        <option value="auto">Auto</option>
                        <option value="enabled">Enabled (all tools)</option>
                        <option value="disabled">Disabled</option>
                      </select>
                      <p className="text-[11px] text-zinc-500">
                        Scans your system for context before generating.
                      </p>
                    </div>
                    <div className="flex items-end pb-1">
                      <label className="flex items-center gap-2 text-sm text-zinc-300 cursor-pointer">
                        <input
                          type="checkbox"
                          checked={autoIncludeContexts}
                          onChange={(e) => setAutoIncludeContexts(e.target.checked)}
                          className="w-4 h-4 rounded border-zinc-600 bg-zinc-800"
                        />
                        Auto-include contexts
                        <span className="relative group">
                          <Info className="w-3 h-3 text-zinc-500 cursor-help" />
                          <span className="absolute bottom-full left-1/2 -translate-x-1/2 mb-1 hidden group-hover:block w-48 p-2 bg-zinc-700 border border-zinc-600 rounded text-[10px] text-zinc-300 z-50 shadow-lg">
                            Automatically matches and includes relevant knowledge base documents
                            based on keywords in your description.
                          </span>
                        </span>
                      </label>
                    </div>
                    <div className="flex items-end pb-1">
                      <label className="flex items-center gap-2 text-sm text-zinc-300 cursor-pointer">
                        <input
                          type="checkbox"
                          checked={investigateCodebase}
                          onChange={(e) => setInvestigateCodebase(e.target.checked)}
                          className="w-4 h-4 rounded border-zinc-600 bg-zinc-800"
                        />
                        Investigate codebase
                        <span className="relative group">
                          <Info className="w-3 h-3 text-zinc-500 cursor-help" />
                          <span className="absolute bottom-full left-1/2 -translate-x-1/2 mb-1 hidden group-hover:block w-52 p-2 bg-zinc-700 border border-zinc-600 rounded text-[10px] text-zinc-300 z-50 shadow-lg">
                            Run an AI investigation step before generating the workflow. Analyzes
                            project structure to produce a more targeted workflow. Adds ~30s to
                            generation time.
                          </span>
                        </span>
                      </label>
                    </div>
                    <div className="flex items-end pb-1">
                      <label className="flex items-center gap-2 text-sm text-zinc-300 cursor-pointer">
                        <input
                          type="checkbox"
                          checked={includeDesignGuidance}
                          onChange={(e) => setIncludeDesignGuidance(e.target.checked)}
                          className="w-4 h-4 rounded border-zinc-600 bg-zinc-800"
                        />
                        Design guidance
                        <span className="relative group">
                          <Info className="w-3 h-3 text-zinc-500 cursor-help" />
                          <span className="absolute bottom-full left-1/2 -translate-x-1/2 mb-1 hidden group-hover:block w-52 p-2 bg-zinc-700 border border-zinc-600 rounded text-[10px] text-zinc-300 z-50 shadow-lg">
                            Include frontend design quality guidance (typography, color, motion,
                            spatial composition, anti-AI-slop rules) in generated workflows. Enable
                            for design-focused frontend tasks.
                          </span>
                        </span>
                      </label>
                    </div>
                    <div>
                      <label
                        htmlFor="generate-verification-depth"
                        className="text-sm text-zinc-300"
                      >
                        Verification depth
                        <span className="relative group ml-1">
                          <Info className="w-3 h-3 text-zinc-500 cursor-help inline" />
                          <span className="absolute bottom-full left-1/2 -translate-x-1/2 mb-1 hidden group-hover:block w-52 p-2 bg-zinc-700 border border-zinc-600 rounded text-[10px] text-zinc-300 z-50 shadow-lg">
                            Controls how many verification steps are generated. Higher levels
                            include checks for known issues and exploratory anomaly detection.
                          </span>
                        </span>
                      </label>
                      <select
                        id="generate-verification-depth"
                        value={verificationDepth}
                        onChange={(e) =>
                          setVerificationDepth(e.target.value as typeof verificationDepth)
                        }
                        className="w-full mt-1 px-2 py-1.5 text-sm bg-zinc-800 border border-zinc-600 rounded focus:outline-hidden focus:ring-1 focus:ring-purple-500/50 text-zinc-200"
                      >
                        <option value="smoke">Smoke — minimal build/render checks</option>
                        <option value="standard">Standard — spec-driven verification</option>
                        <option value="thorough">Thorough — standard + anomaly detection</option>
                        <option value="regression">Regression — standard + all known issues</option>
                      </select>
                    </div>
                  </div>

                  {/* Per-Phase Model Overrides */}
                  <div className="col-span-2">
                    <button
                      type="button"
                      onClick={() => {
                        // Toggle visibility by setting/clearing overrides
                        const el = document.getElementById("gen-phase-overrides");
                        if (el) el.classList.toggle("hidden");
                      }}
                      className="flex items-center gap-2 text-xs text-zinc-400 hover:text-zinc-200 transition-colors mb-2"
                    >
                      <ChevronRight className="w-3.5 h-3.5" />
                      Per-Phase Model Overrides
                      {generationModelOverrides &&
                        Object.keys(generationModelOverrides).length > 0 && (
                          <span className="px-1.5 py-0.5 text-[10px] font-medium bg-purple-500/20 text-purple-400 rounded">
                            Active
                          </span>
                        )}
                    </button>
                    <div id="gen-phase-overrides" className="hidden space-y-2 pl-1">
                      <p className="text-[10px] text-zinc-500">
                        Override provider/model for investigation and generation phases. Empty =
                        inherit from the provider/model above.
                      </p>
                      {MODEL_OVERRIDE_PHASES.filter((p) =>
                        ["investigation", "generation"].includes(p.key),
                      ).map((phase) => {
                        const cfg = generationModelOverrides?.[phase.key];
                        const phaseProvider = cfg?.provider ?? "";
                        const phaseModel = cfg?.model ?? "";
                        const selectClass =
                          "flex-1 h-7 px-2 rounded bg-zinc-800 border border-zinc-700 text-zinc-200 text-[11px] focus:outline-hidden focus:ring-2 focus:ring-blue-500/50";
                        return (
                          <div key={phase.key} className="flex items-center gap-2">
                            <span
                              className="text-[11px] text-zinc-400 w-24 shrink-0 truncate"
                              title={phase.label}
                            >
                              {phase.label}
                            </span>
                            <select
                              className={selectClass}
                              value={phaseProvider}
                              onChange={(e) => {
                                const current = { ...(generationModelOverrides ?? {}) };
                                const phaseCfg = { ...(current[phase.key] ?? {}) };
                                if (e.target.value) {
                                  phaseCfg.provider = e.target.value;
                                } else {
                                  delete phaseCfg.provider;
                                }
                                // Reset model on provider change
                                if (e.target.value !== phaseProvider) delete phaseCfg.model;
                                if (!phaseCfg.provider && !phaseCfg.model) {
                                  delete current[phase.key];
                                } else {
                                  current[phase.key] = phaseCfg;
                                }
                                setGenerationModelOverrides(
                                  Object.keys(current).length > 0 ? current : undefined,
                                );
                              }}
                            >
                              <option value="">Inherit</option>
                              {PROVIDER_OPTIONS.filter((p) => p.value !== "").map((opt) => (
                                <option key={opt.value} value={opt.value}>
                                  {opt.label}
                                </option>
                              ))}
                            </select>
                            {phaseProvider && MODELS_BY_PROVIDER[phaseProvider] ? (
                              <select
                                className={selectClass}
                                value={phaseModel}
                                onChange={(e) => {
                                  const current = { ...(generationModelOverrides ?? {}) };
                                  const phaseCfg = { ...(current[phase.key] ?? {}) };
                                  if (e.target.value) {
                                    phaseCfg.model = e.target.value;
                                  } else {
                                    delete phaseCfg.model;
                                  }
                                  if (!phaseCfg.provider && !phaseCfg.model) {
                                    delete current[phase.key];
                                  } else {
                                    current[phase.key] = phaseCfg;
                                  }
                                  setGenerationModelOverrides(
                                    Object.keys(current).length > 0 ? current : undefined,
                                  );
                                }}
                              >
                                {MODELS_BY_PROVIDER[phaseProvider]!.map((opt) => (
                                  <option key={opt.value} value={opt.value}>
                                    {opt.label}
                                  </option>
                                ))}
                              </select>
                            ) : (
                              <div className="flex-1" />
                            )}
                          </div>
                        );
                      })}
                    </div>
                  </div>
                </div>
              )}
            </div>
          </div>
        </div>
      </div>

      <ActionResultLine result={templateResult} className="shrink-0 mx-6 mb-2" />

      {/* Error Banner */}
      {error && (
        <div className="shrink-0 mx-6 mb-2">
          <div className="flex items-start gap-2 p-3 bg-red-500/10 border border-red-500/30 rounded-md">
            <AlertCircle className="w-4 h-4 text-red-400 shrink-0 mt-0.5" />
            <div className="flex-1 text-sm text-red-400">{error}</div>
            <button
              onClick={() => setError(null)}
              className="text-red-400/60 hover:text-red-400 shrink-0"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          </div>
        </div>
      )}

      {/* Actions - fixed footer */}
      <div className="shrink-0 border-t border-zinc-800 bg-zinc-900/50 px-6 py-3">
        <div className="flex items-center gap-3">
          <button
            onClick={handleGenerate}
            disabled={!canGenerate || submittingAction !== null}
            className={`flex items-center gap-2 px-6 py-2 rounded-md font-medium transition-colors disabled:opacity-50 disabled:cursor-not-allowed ${
              hasSpecsSelected && !batchMode
                ? "bg-emerald-600 text-white hover:bg-emerald-700"
                : `${accentColors.bgSolid} text-white hover:opacity-90`
            }`}
          >
            {submittingAction === "generate" ? (
              <Loader2 className="w-4 h-4 animate-spin" />
            ) : hasSpecsSelected && !batchMode ? (
              <Zap className="w-4 h-4" />
            ) : (
              <Sparkles className="w-4 h-4" />
            )}
            {submittingAction === "generate"
              ? "Starting..."
              : batchMode
                ? `Generate All (${batchEntries.filter((e) => e.prompt.trim()).length})`
                : hasSpecsSelected
                  ? `Build from Specs (${selectedGroupIds.size} groups)`
                  : "Generate"}
          </button>
          <button
            onClick={handleGenerateAndRun}
            disabled={!canGenerate || submittingAction !== null}
            className={`flex items-center gap-2 px-6 py-2 rounded-md font-medium border transition-colors disabled:opacity-50 disabled:cursor-not-allowed ${
              hasSpecsSelected && !batchMode
                ? "border-emerald-600 bg-emerald-500/10 text-emerald-300 hover:bg-emerald-500/20"
                : "border-zinc-600 bg-zinc-800 text-zinc-200 hover:bg-zinc-700"
            }`}
          >
            {submittingAction === "generate-and-run" ? (
              <Loader2 className="w-4 h-4 animate-spin" />
            ) : (
              <Play className="w-4 h-4" />
            )}
            {submittingAction === "generate-and-run"
              ? "Starting..."
              : batchMode
                ? `Generate & Run All (${batchEntries.filter((e) => e.prompt.trim()).length})`
                : hasSpecsSelected
                  ? "Build & Run"
                  : "Generate & Run"}
          </button>
        </div>
      </div>
    </div>
  );
}
