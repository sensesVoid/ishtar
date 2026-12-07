import { useMemo, useState } from "react";
import { Check, ChevronDown, Search, Wrench } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";

import { formatTokenLimit, type ModelRef, type ModelSummary, type ProviderSummary } from "@/features/chat/types";

export interface ModelPickerProps {
  providers: ProviderSummary[];
  models: ModelSummary[];
  value: ModelRef | null;
  onChange: (model: ModelRef | null) => void;
  disabled?: boolean;
  /** Accessible label for the trigger button. Defaults to "Model". */
  label?: string;
}

interface ModelGroup {
  provider: ProviderSummary | null;
  providerId: string;
  models: ModelSummary[];
}

/** Why a disabled model cannot be picked, from its provider's activation. */
function disabledReason(provider: ProviderSummary | null): string {
  if (provider && provider.activation === "disabled") {
    return "Provider disabled";
  }
  if (provider && provider.activation !== "enabled") {
    return `Provider ${provider.activation}`;
  }
  return "Unavailable from provider";
}

function sameModel(a: ModelRef | null, b: ModelSummary): boolean {
  return a != null && a.provider_id === b.provider_id && a.model_id === b.model_id;
}

/**
 * Searchable model picker grouped by provider (COR-04). Shows context and
 * output limits plus a tools badge; disabled models stay visible with the
 * provider's reason and cannot be selected.
 */
export function ModelPicker({
  providers,
  models,
  value,
  onChange,
  disabled = false,
  label = "Model",
}: ModelPickerProps) {
  const [open, setOpen] = useState(false);
  const [filter, setFilter] = useState("");

  const providerById = useMemo(
    () => new Map(providers.map((provider) => [provider.id, provider])),
    [providers],
  );

  const selectedModel = useMemo(
    () => models.find((model) => sameModel(value, model)) ?? null,
    [models, value],
  );

  const groups = useMemo<ModelGroup[]>(() => {
    const needle = filter.trim().toLowerCase();
    const visible = models.filter(
      (model) =>
        needle.length === 0 ||
        model.name.toLowerCase().includes(needle) ||
        model.model_id.toLowerCase().includes(needle) ||
        model.provider_id.toLowerCase().includes(needle) ||
        (providerById.get(model.provider_id)?.name.toLowerCase().includes(needle) ?? false),
    );
    const byProvider = new Map<string, ModelGroup>();
    for (const model of visible) {
      let group = byProvider.get(model.provider_id);
      if (!group) {
        group = {
          provider: providerById.get(model.provider_id) ?? null,
          providerId: model.provider_id,
          models: [],
        };
        byProvider.set(model.provider_id, group);
      }
      group.models.push(model);
    }
    // Keep provider order from the gateway; unknown providers sort last.
    const ordered = [...byProvider.values()].sort((a, b) => {
      const aIndex = providers.findIndex((p) => p.id === a.providerId);
      const bIndex = providers.findIndex((p) => p.id === b.providerId);
      const aRank = aIndex === -1 ? Number.MAX_SAFE_INTEGER : aIndex;
      const bRank = bIndex === -1 ? Number.MAX_SAFE_INTEGER : bIndex;
      return aRank - bRank;
    });
    return ordered;
  }, [models, filter, providerById, providers]);

  const triggerText = selectedModel
    ? selectedModel.name
    : value
      ? `${value.provider_id}/${value.model_id}`
      : "Select model";

  return (
    <div className="relative">
      <Button
        type="button"
        variant="outline"
        disabled={disabled}
        aria-label={`${label}: ${triggerText}`}
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
        className="w-full justify-between"
      >
        <span className="truncate">
          <span className="text-muted-foreground">{label}: </span>
          {triggerText}
        </span>
        <ChevronDown className="h-4 w-4 shrink-0" />
      </Button>

      {open ? (
        <div
          className="absolute left-0 right-0 top-full z-30 mt-1 rounded-md border bg-popover text-popover-foreground shadow-md"
          data-testid="model-picker-panel"
        >
          <div className="relative border-b p-2">
            <Search className="pointer-events-none absolute left-4 top-1/2 h-4 w-4 -translate-y-1/2 text-muted-foreground" />
            <Input
              value={filter}
              onChange={(event) => setFilter(event.target.value)}
              placeholder="Filter models…"
              aria-label="Filter models"
              className="pl-8"
              autoFocus
            />
          </div>
          <div className="max-h-72 overflow-y-auto p-1">
            {groups.length === 0 ? (
              <p className="px-2 py-3 text-sm text-muted-foreground">
                No models match “{filter}”.
              </p>
            ) : (
              groups.map((group) => (
                <div key={group.providerId} className="py-1">
                  <p className="px-2 py-1 text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                    {group.provider?.name ?? group.providerId}
                  </p>
                  <ul>
                    {group.models.map((model) => {
                      const selected = sameModel(value, model);
                      const reason = model.enabled
                        ? null
                        : disabledReason(group.provider);
                      return (
                        <li key={`${model.provider_id}/${model.model_id}`}>
                          <button
                            type="button"
                            disabled={reason != null}
                            aria-pressed={selected}
                            onClick={() => {
                              onChange({ provider_id: model.provider_id, model_id: model.model_id });
                              setOpen(false);
                              setFilter("");
                            }}
                            className={cn(
                              "flex w-full items-start gap-2 rounded-md px-2 py-1.5 text-left text-sm hover:bg-accent disabled:cursor-not-allowed disabled:opacity-60 disabled:hover:bg-transparent",
                              selected && "bg-accent",
                            )}
                          >
                            <span className="mt-0.5 w-4 shrink-0">
                              {selected ? <Check className="h-4 w-4" /> : null}
                            </span>
                            <span className="min-w-0 flex-1">
                              <span className="block truncate font-medium">{model.name}</span>
                              <span className="block text-xs text-muted-foreground">
                                {model.provider_id}/{model.model_id}
                                {model.context_limit != null
                                  ? ` · ${formatTokenLimit(model.context_limit)} context`
                                  : ""}
                                {model.output_limit != null
                                  ? ` · ${formatTokenLimit(model.output_limit)} output`
                                  : ""}
                              </span>
                              {reason ? (
                                <span className="block text-xs text-destructive">{reason}</span>
                              ) : null}
                            </span>
                            {model.tools ? (
                              <Badge variant="secondary" className="shrink-0 gap-1">
                                <Wrench className="h-3 w-3" />
                                Tools
                              </Badge>
                            ) : null}
                          </button>
                        </li>
                      );
                    })}
                  </ul>
                </div>
              ))
            )}
          </div>
        </div>
      ) : null}
    </div>
  );
}
