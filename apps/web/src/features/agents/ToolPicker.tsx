import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  TOOL_RISKS,
  isHighRisk,
  toolRefProblems,
  type ToolRisk,
  type ToolSummary,
} from "@/features/agents/types";
import { cn } from "@/lib/utils";

export interface ToolPickerProps {
  /** Registry projection rows from `GET /tools`. */
  tools: ToolSummary[];
  selectedKeys: string[];
  onChange: (keys: string[]) => void;
  /** Whether high/critical tools were explicitly enabled by the human. */
  highRiskEnabled: boolean;
  onHighRiskEnabledChange: (enabled: boolean) => void;
  loading?: boolean;
  error?: string | null;
}

const RISK_HEADING: Record<ToolRisk, string> = {
  low: "Low risk",
  medium: "Medium risk",
  high: "High risk",
  critical: "Critical risk",
};

/**
 * Tool assignment picker (AGT-07), grouped by risk. Only registered
 * tools can be selected — unknown keys cannot be picked and any
 * stored unknown ref renders as a removable warning that blocks
 * saving. High/critical tools stay disabled (dimmed) until the human
 * explicitly enables them; turning that back off drops their
 * selection. Instance-disabled tools (e.g. `shell.exec` in shipped
 * v1) stay disabled regardless. Nothing here grants permission by
 * itself: assignment is enforced per call by the AGT-03/AGT-05 gates.
 */
export function ToolPicker({
  tools,
  selectedKeys,
  onChange,
  highRiskEnabled,
  onHighRiskEnabledChange,
  loading = false,
  error = null,
}: ToolPickerProps) {
  const byKey = new Map(tools.map((tool) => [tool.key, tool]));
  // Unknown-ref warnings only apply once the registry has settled.
  const unknown =
    loading || error ? [] : toolRefProblems(selectedKeys, tools).unknown;

  function toggleExplicit(enabled: boolean) {
    onHighRiskEnabledChange(enabled);
    if (!enabled) {
      // Turning the explicit enable off must not silently keep
      // high/critical selections: drop them in the same gesture.
      onChange(
        selectedKeys.filter((key) => {
          const tool = byKey.get(key);
          return !tool || !isHighRisk(tool.risk);
        }),
      );
    }
  }

  function toggle(key: string, checked: boolean) {
    onChange(checked ? [...selectedKeys, key] : selectedKeys.filter((k) => k !== key));
  }

  function remove(key: string) {
    onChange(selectedKeys.filter((selected) => selected !== key));
  }

  return (
    <div className="space-y-3">
      <label className="flex items-center gap-2 text-sm">
        <input
          type="checkbox"
          className="h-4 w-4"
          checked={highRiskEnabled}
          onChange={(event) => toggleExplicit(event.target.checked)}
        />
        Explicitly enable high-risk tools
      </label>
      <p className="-mt-1 text-xs text-muted-foreground">
        High/critical tools need per-call human approval even when enabled.
      </p>

      {loading ? (
        <p className="text-sm text-muted-foreground">Loading tools…</p>
      ) : error ? (
        <p className="text-sm text-destructive">{error}</p>
      ) : (
        <div className="max-h-72 space-y-3 overflow-y-auto rounded-md border p-2">
          {TOOL_RISKS.map((risk) => {
            const group = tools.filter((tool) => tool.risk === risk);
            if (group.length === 0) return null;
            return (
              <div key={risk} className="space-y-1">
                <p className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                  {RISK_HEADING[risk]}
                </p>
                {group.map((tool) => {
                  const needsExplicit = isHighRisk(tool.risk);
                  const disabled =
                    !tool.enabled || (needsExplicit && !highRiskEnabled);
                  const reason = !tool.enabled
                    ? "Disabled instance-wide"
                    : needsExplicit && !highRiskEnabled
                      ? "Enable explicitly to select"
                      : null;
                  return (
                    <label
                      key={tool.key}
                      className={cn(
                        "flex items-start gap-2 rounded px-1 py-1 text-sm",
                        disabled && "opacity-60",
                      )}
                    >
                      <input
                        type="checkbox"
                        className="mt-0.5 h-4 w-4"
                        checked={selectedKeys.includes(tool.key)}
                        disabled={disabled}
                        onChange={(event) => toggle(tool.key, event.target.checked)}
                      />
                      <span className="min-w-0 flex-1">
                        <span className="font-mono font-medium">{tool.key}</span>{" "}
                        <span>{tool.name}</span>
                        <span className="block text-xs text-muted-foreground">
                          {tool.description}
                          {reason ? ` · ${reason}` : ""}
                        </span>
                      </span>
                      {needsExplicit ? (
                        <Badge variant="outline" className="shrink-0">
                          {tool.risk}
                        </Badge>
                      ) : null}
                    </label>
                  );
                })}
              </div>
            );
          })}
          {tools.length === 0 ? (
            <p className="text-sm text-muted-foreground">No tools registered.</p>
          ) : null}
        </div>
      )}

      {unknown.map((key) => (
        <div key={`unknown-${key}`} className="flex flex-wrap items-center gap-2 text-sm">
          <p className="text-destructive">
            Unknown tool “{key}” is not in the registry — remove it to save.
          </p>
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-label={`Remove tool ${key}`}
            onClick={() => remove(key)}
          >
            Remove
          </Button>
        </div>
      ))}
    </div>
  );
}
