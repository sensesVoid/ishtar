import { useRef, useState, type KeyboardEvent } from "react";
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

function sanitizeIdPart(value: string): string {
  const cleaned = value.replace(/[^A-Za-z0-9_-]+/g, "-").replace(/^-+|-+$/g, "");
  return cleaned === "" ? "tab" : cleaned;
}

/**
 * Tabbed text sections (GUI-05 polish): roving tabindex with arrow-key
 * navigation, ARIA tab wiring, and selection state that survives
 * re-renders with fresh prop objects (the first tab is the fallback
 * when the active id disappears).
 */
export function TabsView({ tabs }: TabsProps) {
  const [activeId, setActiveId] = useState(tabs[0]?.id ?? "");
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const active = tabs.find((tab) => tab.id === activeId) ?? tabs[0];
  const activeIndex = active ? tabs.indexOf(active) : 0;

  const selectTab = (index: number, focus = false) => {
    const tab = tabs[index];
    if (!tab) return;
    setActiveId(tab.id);
    if (focus) tabRefs.current[index]?.focus();
  };

  const onKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    const last = tabs.length - 1;
    switch (event.key) {
      case "ArrowRight":
        event.preventDefault();
        selectTab(activeIndex >= last ? 0 : activeIndex + 1, true);
        break;
      case "ArrowLeft":
        event.preventDefault();
        selectTab(activeIndex <= 0 ? last : activeIndex - 1, true);
        break;
      case "Home":
        event.preventDefault();
        selectTab(0, true);
        break;
      case "End":
        event.preventDefault();
        selectTab(last, true);
        break;
      default:
        break;
    }
  };

  return (
    <div>
      <div role="tablist" aria-label="Sections" className="flex flex-wrap gap-1 border-b">
        {tabs.map((tab, index) => {
          const isActive = tab.id === active?.id;
          const tabId = `openui-tab-${sanitizeIdPart(tab.id)}`;
          const panelId = `openui-tabpanel-${sanitizeIdPart(tab.id)}`;
          return (
            <button
              key={tab.id}
              ref={(element) => {
                tabRefs.current[index] = element;
              }}
              id={tabId}
              type="button"
              role="tab"
              aria-selected={isActive}
              aria-controls={panelId}
              tabIndex={isActive ? 0 : -1}
              onClick={() => selectTab(index)}
              onKeyDown={onKeyDown}
              className={cn(
                "px-3 py-2 text-sm font-medium",
                isActive
                  ? "border-b-2 border-primary text-foreground"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              {tab.label}
            </button>
          );
        })}
      </div>
      {active !== undefined ? (
        <div
          id={`openui-tabpanel-${sanitizeIdPart(active.id)}`}
          role="tabpanel"
          aria-labelledby={`openui-tab-${sanitizeIdPart(active.id)}`}
          className="pt-3 text-sm"
        >
          {active.text}
        </div>
      ) : null}
    </div>
  );
}

export const Tabs = defineComponent({
  name: "Tabs",
  description:
    "Tabbed sections with text panels. tabs items are {id, label, text} (1-20). Selection is keyboard navigable and preserved across re-renders.",
  props: TabsPropsSchema,
  component: ({ props }) => <TabsView {...props} />,
});
