import { useState } from "react";
import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { cn } from "@/lib/utils";

const tabSchema = z.object({
  id: z.string().min(1),
  label: z.string(),
  text: z.string(),
});

export const TabsPropsSchema = z.object({
  tabs: z.array(tabSchema).min(1).max(20),
});

export type TabsProps = z.infer<typeof TabsPropsSchema>;

/**
 * GUI-01 minimal tabs: text panels only. Component-child tab content is
 * part of the GUI-05 approved-set polish.
 */
export function TabsView({ tabs }: TabsProps) {
  const [activeId, setActiveId] = useState(tabs[0]?.id ?? "");
  const active = tabs.find((tab) => tab.id === activeId) ?? tabs[0];
  return (
    <div>
      <div role="tablist" className="flex gap-1 border-b">
        {tabs.map((tab) => (
          <button
            key={tab.id}
            type="button"
            role="tab"
            aria-selected={tab.id === active?.id}
            onClick={() => {
              setActiveId(tab.id);
            }}
            className={cn(
              "px-3 py-2 text-sm font-medium",
              tab.id === active?.id
                ? "border-b-2 border-primary text-foreground"
                : "text-muted-foreground hover:text-foreground",
            )}
          >
            {tab.label}
          </button>
        ))}
      </div>
      {active !== undefined ? (
        <div role="tabpanel" className="pt-3 text-sm">
          {active.text}
        </div>
      ) : null}
    </div>
  );
}

export const Tabs = defineComponent({
  name: "Tabs",
  description:
    "Tabbed sections with text panels. tabs items are {id, label, text} (1-20). Component content inside tabs belongs to GUI-05.",
  props: TabsPropsSchema,
  component: ({ props }) => <TabsView {...props} />,
});
