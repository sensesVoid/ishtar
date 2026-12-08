import { useEffect, useRef, useState, type FormEvent } from "react";
import { useQuery } from "@tanstack/react-query";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { listModelCatalogue } from "@/features/chat/api";
import { ModelPicker } from "@/features/chat/ModelPicker";
import { formatTokenLimit, type ModelRef } from "@/features/chat/types";
import { listSkills } from "@/features/memory/api";
import {
  AGENT_STATUSES,
  MEMORY_SCOPES,
  diffAgentFields,
  isHighRisk,
  limitsFromUnknown,
  skillRefProblems,
  toolRefProblems,
  type Agent,
} from "@/features/agents/types";
import { SkillPicker } from "@/features/agents/SkillPicker";
import { ToolPicker } from "@/features/agents/ToolPicker";
import { listTools, type AgentFormValues } from "@/features/agents/api";
import { cn } from "@/lib/utils";

export interface AgentFormProps {
  /** Existing agent to edit; `null`/absent renders the create form. */
  initial?: Agent | null;
  /** Currently assigned tool keys for `initial` (edit form). */
  initialToolKeys?: string[];
  pending?: boolean;
  /**
   * Set after a 409: the server's current agent/tools. Renders the
   * diff/reload prompt; the form keeps the human's edits until reload.
   */
  conflict?: { serverAgent: Agent; serverToolKeys: string[] } | null;
  onReload?: () => void;
  onSubmit: (values: AgentFormValues) => Promise<void>;
}

const selectClass =
  "flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm";

function parseLimit(raw: string): number | undefined {
  const trimmed = raw.trim();
  if (trimmed === "") return undefined;
  const value = Number(trimmed);
  return Number.isFinite(value) && value >= 0 ? value : undefined;
}

function limitText(value: number | undefined): string {
  return value == null ? "" : String(value);
}

/**
 * Create/edit agent form (AGT-07) with the eight required sections:
 * Identity, Model, Instructions, Skills, Tools, Memory, Limits, and a
 * read-only Permissions summary (no free-form JSON anywhere). Saves
 * hand ids + config upward (`skill_ids`, tool keys, limits) — never
 * skill bodies/names/triggers. Stored retired/missing skill refs and
 * unknown tool refs render as removable warnings in the pickers and
 * block saving here; the server re-validates independently.
 */
export function AgentForm({
  initial = null,
  initialToolKeys = [],
  pending = false,
  conflict = null,
  onReload,
  onSubmit,
}: AgentFormProps) {
  const skillsQuery = useQuery({ queryKey: ["skills"], queryFn: listSkills });
  const toolsQuery = useQuery({ queryKey: ["tools"], queryFn: listTools });
  const modelsQuery = useQuery({
    queryKey: ["models"],
    queryFn: listModelCatalogue,
  });

  const [name, setName] = useState(initial?.name ?? "");
  const [role, setRole] = useState(initial?.role ?? "");
  const [description, setDescription] = useState(initial?.description ?? "");
  const [status, setStatus] = useState(initial?.status ?? "active");
  const [instructions, setInstructions] = useState(initial?.instructions ?? "");
  const [modelRef, setModelRef] = useState<ModelRef | null>(() =>
    initial?.model_provider && initial?.model_id
      ? { provider_id: initial.model_provider, model_id: initial.model_id }
      : null,
  );
  const [skillIds, setSkillIds] = useState<number[]>(initial?.skill_ids ?? []);
  const [toolKeys, setToolKeys] = useState<string[]>(initialToolKeys);
  const [memoryScope, setMemoryScope] = useState(initial?.memory_scope ?? "project");
  const initialLimits = limitsFromUnknown(initial?.limits);
  const [durationMs, setDurationMs] = useState(limitText(initialLimits.maxDurationMs));
  const [maxTokens, setMaxTokens] = useState(limitText(initialLimits.maxTokens));
  const [maxToolCalls, setMaxToolCalls] = useState(limitText(initialLimits.maxToolCalls));
  const [maxCostUsd, setMaxCostUsd] = useState(limitText(initialLimits.maxCostUsd));
  const [highRiskEnabled, setHighRiskEnabled] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // A stored high/critical assignment was explicitly enabled when it
  // was made: start the picker toggle on once the catalog resolves.
  const highRiskInitRef = useRef(false);
  const toolsCatalog = toolsQuery.data?.items ?? [];
  const toolsSettled = !toolsQuery.isPending && !toolsQuery.isError;
  useEffect(() => {
    if (highRiskInitRef.current || !toolsQuery.data) return;
    highRiskInitRef.current = true;
    const storedHigh = initialToolKeys.some((key) => {
      const tool = toolsQuery.data.items.find((t) => t.key === key);
      return tool != null && isHighRisk(tool.risk);
    });
    if (storedHigh) setHighRiskEnabled(true);
    // Mount-time initialToolKeys only; catalog arrival is the trigger.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [toolsQuery.data]);

  const skillsCatalog = skillsQuery.data?.items ?? [];
  const skillsSettled = !skillsQuery.isPending && !skillsQuery.isError;
  const skillProblems = skillsSettled
    ? skillRefProblems(skillIds, skillsCatalog)
    : { missing: [], retired: [] };
  const toolProblems = toolsSettled
    ? toolRefProblems(toolKeys, toolsCatalog)
    : { unknown: [] };
  const selectedTools = toolKeys
    .map((key) => toolsCatalog.find((tool) => tool.key === key))
    .filter((tool) => tool != null);
  const highRiskSelected = selectedTools.some((tool) => isHighRisk(tool.risk));
  const highRiskBlocked = highRiskSelected && !highRiskEnabled;

  const refsBlocked =
    skillProblems.missing.length > 0 ||
    skillProblems.retired.length > 0 ||
    toolProblems.unknown.length > 0 ||
    highRiskBlocked;
  const blankBlocked = name.trim() === "" || instructions.trim() === "";
  const limitsInvalid =
    [durationMs, maxTokens, maxToolCalls]
      .map(parseLimit)
      .some((value, i) => (i === 0 ? durationMs : i === 1 ? maxTokens : maxToolCalls).trim() !== "" && value == null) ||
    (maxCostUsd.trim() !== "" && parseLimit(maxCostUsd) == null);
  const blocked = refsBlocked || blankBlocked || limitsInvalid;

  const modelCatalogue = modelsQuery.data;
  const selectedModel =
    modelRef != null
      ? (modelCatalogue?.items.find(
          (model) =>
            model.provider_id === modelRef.provider_id &&
            model.model_id === modelRef.model_id,
        ) ?? null)
      : null;

  const diffLabels =
    conflict && initial ? diffAgentFields(initial, conflict.serverAgent) : [];
  const toolsChanged =
    conflict != null &&
    [...initialToolKeys].sort().join(",") !== [...conflict.serverToolKeys].sort().join(",");

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (blocked) {
      setError("Fix the highlighted issues before saving.");
      return;
    }
    setError(null);
    try {
      await onSubmit({
        name: name.trim(),
        description,
        role,
        instructions,
        modelProvider: modelRef?.provider_id ?? null,
        modelId: modelRef?.model_id ?? null,
        skillIds,
        toolKeys,
        memoryScope,
        limits: {
          maxDurationMs: parseLimit(durationMs),
          maxTokens: parseLimit(maxTokens),
          maxToolCalls: parseLimit(maxToolCalls),
          maxCostUsd: parseLimit(maxCostUsd),
        },
        status,
      });
    } catch {
      // The page surfaces the failure (toast / 409 conflict prompt);
      // keep every field so the human can retry without retyping.
    }
  }

  return (
    <form onSubmit={handleSubmit} className="space-y-6" noValidate>
      {conflict ? (
        <div
          role="alert"
          className="space-y-2 rounded-md border border-destructive/50 bg-destructive/10 px-4 py-3 text-sm"
        >
          <p>
            Version conflict: the server is now at version{" "}
            {conflict.serverAgent.version}
            {initial ? `; you were editing version ${initial.version}` : ""}. Your
            edits were not saved.
          </p>
          {diffLabels.length > 0 ? (
            <p>Changed on the server: {diffLabels.join(", ")}.</p>
          ) : null}
          {toolsChanged ? <p>Tools also changed on the server.</p> : null}
          <Button type="button" variant="outline" size="sm" onClick={onReload}>
            Reload latest version
          </Button>
        </div>
      ) : null}

      <fieldset className="space-y-3">
        <legend className="text-base font-semibold">Identity</legend>
        <div className="grid gap-3 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label htmlFor="agent-name">Name</Label>
            <Input
              id="agent-name"
              value={name}
              onChange={(event) => setName(event.target.value)}
              placeholder="Research Analyst"
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="agent-role">Role</Label>
            <Input
              id="agent-role"
              value={role}
              onChange={(event) => setRole(event.target.value)}
              placeholder="researcher"
            />
          </div>
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label htmlFor="agent-description">Description</Label>
            <Input
              id="agent-description"
              value={description}
              onChange={(event) => setDescription(event.target.value)}
              placeholder="What does this agent do?"
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="agent-status">Status</Label>
            <select
              id="agent-status"
              className={selectClass}
              value={status}
              onChange={(event) => setStatus(event.target.value as typeof status)}
            >
              {AGENT_STATUSES.map((value) => (
                <option key={value} value={value}>
                  {value[0].toUpperCase() + value.slice(1)}
                </option>
              ))}
            </select>
          </div>
        </div>
      </fieldset>

      <fieldset className="space-y-3">
        <legend className="text-base font-semibold">Model</legend>
        {modelsQuery.isPending ? (
          <p className="text-sm text-muted-foreground">Loading models…</p>
        ) : modelsQuery.isError ? (
          <p className="text-sm text-destructive">
            Could not load models. The stored model selection is kept.
          </p>
        ) : (
          <>
            <ModelPicker
              providers={modelCatalogue?.providers ?? []}
              models={modelCatalogue?.items ?? []}
              value={modelRef}
              onChange={setModelRef}
              label="Model"
            />
            {selectedModel ? (
              <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
                {selectedModel.context_limit != null ? (
                  <span>{formatTokenLimit(selectedModel.context_limit)} context</span>
                ) : null}
                {selectedModel.output_limit != null ? (
                  <span>{formatTokenLimit(selectedModel.output_limit)} output</span>
                ) : null}
                {selectedModel.tools ? (
                  <Badge variant="secondary">Tools capable</Badge>
                ) : (
                  <span>No tool support</span>
                )}
              </div>
            ) : modelRef ? (
              <p className="text-xs text-muted-foreground">
                Stored model {modelRef.provider_id}/{modelRef.model_id} is not in
                the current catalogue.
              </p>
            ) : null}
          </>
        )}
      </fieldset>

      <fieldset className="space-y-3">
        <legend className="text-base font-semibold">Instructions</legend>
        <div className="space-y-1.5">
          <Label htmlFor="agent-instructions">Instructions (markdown)</Label>
          <Textarea
            id="agent-instructions"
            value={instructions}
            onChange={(event) => setInstructions(event.target.value)}
            rows={6}
            placeholder="You are a careful research analyst…"
          />
          <p
            className="text-xs text-muted-foreground"
            data-testid="instructions-counter"
            aria-live="polite"
          >
            {instructions.length} characters
          </p>
        </div>
      </fieldset>

      <fieldset className="space-y-3">
        <legend className="text-base font-semibold">Skills</legend>
        <SkillPicker
          skills={skillsCatalog}
          selectedIds={skillIds}
          onChange={setSkillIds}
          loading={skillsQuery.isPending}
          error={
            skillsQuery.isError
              ? "Could not load the skill catalog; stored references cannot be verified right now."
              : null
          }
        />
      </fieldset>

      <fieldset className="space-y-3">
        <legend className="text-base font-semibold">Tools</legend>
        {toolsQuery.isPending ? (
          <p className="text-sm text-muted-foreground">Loading tools…</p>
        ) : (
          <ToolPicker
            tools={toolsCatalog}
            selectedKeys={toolKeys}
            onChange={setToolKeys}
            highRiskEnabled={highRiskEnabled}
            onHighRiskEnabledChange={setHighRiskEnabled}
            loading={toolsQuery.isPending}
            error={
              toolsQuery.isError
                ? "Could not load the tool registry; stored assignments cannot be verified right now."
                : null
            }
          />
        )}
      </fieldset>

      <fieldset className="space-y-3">
        <legend className="text-base font-semibold">Memory</legend>
        <div className="space-y-1.5">
          <Label htmlFor="agent-memory-scope">Memory scope</Label>
          <select
            id="agent-memory-scope"
            className={selectClass}
            value={memoryScope}
            onChange={(event) => setMemoryScope(event.target.value as typeof memoryScope)}
          >
            {MEMORY_SCOPES.map((value) => (
              <option key={value} value={value}>
                {value[0].toUpperCase() + value.slice(1)}
              </option>
            ))}
          </select>
          <p className="text-xs text-muted-foreground">
            Scopes Mem_Gods recall for this agent&apos;s runs.
          </p>
        </div>
      </fieldset>

      <fieldset className="space-y-3">
        <legend className="text-base font-semibold">Limits</legend>
        <div className="grid gap-3 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label htmlFor="agent-limit-duration">Max duration (ms)</Label>
            <Input
              id="agent-limit-duration"
              type="number"
              min={0}
              value={durationMs}
              onChange={(event) => setDurationMs(event.target.value)}
              placeholder="No limit"
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="agent-limit-tokens">Max tokens</Label>
            <Input
              id="agent-limit-tokens"
              type="number"
              min={0}
              value={maxTokens}
              onChange={(event) => setMaxTokens(event.target.value)}
              placeholder="No limit"
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="agent-limit-tool-calls">Max tool calls</Label>
            <Input
              id="agent-limit-tool-calls"
              type="number"
              min={0}
              value={maxToolCalls}
              onChange={(event) => setMaxToolCalls(event.target.value)}
              placeholder="No limit"
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="agent-limit-cost">Max cost (USD)</Label>
            <Input
              id="agent-limit-cost"
              type="number"
              min={0}
              step="any"
              value={maxCostUsd}
              onChange={(event) => setMaxCostUsd(event.target.value)}
              placeholder="No limit"
            />
          </div>
        </div>
      </fieldset>

      <fieldset className="space-y-3">
        <legend className="text-base font-semibold">Permissions</legend>
        <ul className="list-disc space-y-1 pl-5 text-sm text-muted-foreground">
          <li>
            Deny-by-default: only assigned, registered tools can run; unassigned
            or unknown tools are denied.
          </li>
          {selectedTools.some((tool) => tool.risk === "low") ? (
            <li>Low-risk assigned tools run subject to instance policy.</li>
          ) : null}
          {selectedTools.some((tool) => tool.risk === "medium") ? (
            <li>Medium-risk tools require human approval by default.</li>
          ) : null}
          {highRiskSelected ? (
            <li>
              High/critical tools always require an exact-payload human approval
              — approve once or reject, never permanently.
            </li>
          ) : null}
          <li>
            Agents cannot grant themselves permissions, and there is no
            always-approve mode — approvals are human-only: approve once or
            reject, once each.
          </li>
        </ul>
        <p className="text-xs text-muted-foreground">
          Effective policy is enforced server-side (deny-by-default engine);
          this summary is read-only.
        </p>
      </fieldset>

      {refsBlocked ? (
        <p className={cn("text-sm text-destructive")}>
          Fix the highlighted skill/tool references above to save.
        </p>
      ) : null}
      {error ? (
        <p className="text-sm text-destructive" role="alert">
          {error}
        </p>
      ) : null}

      <Button type="submit" disabled={pending || blocked}>
        {pending
          ? initial
            ? "Saving…"
            : "Creating…"
          : initial
            ? "Save changes"
            : "Create agent"}
      </Button>
    </form>
  );
}
