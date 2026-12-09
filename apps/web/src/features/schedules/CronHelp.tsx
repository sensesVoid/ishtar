import { useState } from "react";

import { Button } from "@/components/ui/button";
import { CRON_PRESETS, MISFIRE_POLICIES } from "@/features/schedules/types";

/**
 * Cron reference + presets (AUT-05). Selecting a preset calls
 * `onPreset` when provided (the form fills its cron field);
 * standalone, presets copy to the clipboard.
 */
export function CronHelp({
  onPreset,
}: {
  onPreset?: (cron: string) => void;
} = {}) {
  const [open, setOpen] = useState(false);

  return (
    <div className="space-y-2">
      <Button
        type="button"
        variant="outline"
        size="sm"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
      >
        Cron help
      </Button>
      {open ? (
        <div className="space-y-4 rounded-md border p-4 text-sm">
          <p className="text-muted-foreground">
            Five fields: <span className="font-mono">minute hour day-of-month month day-of-week</span>{" "}
            (an optional leading seconds field makes six). Day-of-week: 1 = Sunday … 7 =
            Saturday. Schedules fire in their configured timezone; nonexistent DST-gap times
            are skipped.
          </p>

          <div>
            <h3 className="mb-2 font-medium">Presets</h3>
            <div className="flex flex-wrap gap-2">
              {CRON_PRESETS.map((preset) => (
                <button
                  key={preset.value}
                  type="button"
                  className="rounded-md border px-2 py-1 font-mono text-xs hover:bg-accent"
                  onClick={() => {
                    if (onPreset) onPreset(preset.value);
                    else void navigator.clipboard?.writeText(preset.value);
                  }}
                >
                  {preset.label} <span className="text-muted-foreground">({preset.value})</span>
                </button>
              ))}
            </div>
          </div>

          <div>
            <h3 className="mb-2 font-medium">Fields</h3>
            <ul className="space-y-1 text-muted-foreground">
              <li><span className="font-mono text-foreground">minute</span> 0–59 — e.g. <span className="font-mono">*/15</span> every 15 minutes</li>
              <li><span className="font-mono text-foreground">hour</span> 0–23 — e.g. <span className="font-mono">9–17</span> weekdays</li>
              <li><span className="font-mono text-foreground">day-of-month</span> 1–31</li>
              <li><span className="font-mono text-foreground">month</span> 1–12 or JAN–DEC</li>
              <li><span className="font-mono text-foreground">day-of-week</span> 1–7 (Sunday–Saturday) or SUN–SAT</li>
            </ul>
          </div>

          <div>
            <h3 className="mb-2 font-medium">Misfire policy</h3>
            <ul className="space-y-1 text-muted-foreground">
              {MISFIRE_POLICIES.map((policy) => (
                <li key={policy.value}>
                  <span className="font-mono text-foreground">{policy.value}</span> — {policy.label}
                </li>
              ))}
            </ul>
          </div>
        </div>
      ) : null}
    </div>
  );
}
