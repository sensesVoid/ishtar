import { defineComponent, type DefinedComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { Card as UiCard, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { cn } from "@/lib/utils";
import { Badge } from "./Badge";
import { Button } from "./Button";
import { Callout } from "./Callout";
import { Chart } from "./Chart";
import { DataTable } from "./DataTable";
import { Form } from "./Form";
import { Metric } from "./Metric";
import { Progress } from "./Progress";
import { Tabs } from "./Tabs";
import { Text } from "./Text";

const gapSchema = z.enum(["none", "xs", "sm", "md", "lg", "xl"]);

const GAP_CLASS: Record<z.infer<typeof gapSchema>, string> = {
  none: "gap-0",
  xs: "gap-1",
  sm: "gap-2",
  md: "gap-4",
  lg: "gap-6",
  xl: "gap-8",
};

type LayoutComponent = DefinedComponent<any>;

/**
 * Layout children may be any registered component, including layouts
 * themselves. The self-references are resolved lazily (the schemas are
 * exported as JSON Schema $defs, so recursion is by reference), which
 * lets Stack contain Grid/Card and Card contain leaf content. The getter
 * runs after this module finishes evaluating, when Stack/Grid/Card exist.
 */
function childSchema() {
  return z.array(
    z.lazy(() =>
      z.union([
        Text.ref,
        Metric.ref,
        DataTable.ref,
        Chart.ref,
        Form.ref,
        Button.ref,
        Badge.ref,
        Progress.ref,
        Tabs.ref,
        Callout.ref,
        Stack.ref,
        Grid.ref,
        Card.ref,
      ]),
    ),
  );
}

export const StackPropsSchema = z.object({
  children: childSchema(),
  gap: gapSchema.optional(),
});

export const GridPropsSchema = z.object({
  children: childSchema(),
  columns: z.number().int().min(1).max(6),
  gap: gapSchema.optional(),
});

export const CardPropsSchema = z.object({
  children: childSchema(),
  title: z.string().optional(),
  description: z.string().optional(),
});

export type StackProps = z.infer<typeof StackPropsSchema>;
export type GridProps = z.infer<typeof GridPropsSchema>;
export type CardProps = z.infer<typeof CardPropsSchema>;

export const Stack: LayoutComponent = defineComponent({
  name: "Stack",
  description:
    "Vertical layout container (the registry root). children is an array of registered components; gap: none|xs|sm|md|lg|xl.",
  props: StackPropsSchema,
  component: ({ props, renderNode }) => (
    <div className={`flex flex-col ${GAP_CLASS[props.gap ?? "md"]}`}>
      {renderNode(props.children)}
    </div>
  ),
});

const GRID_COLUMNS_CLASS: Record<number, string> = {
  1: "sm:grid-cols-1",
  2: "sm:grid-cols-2",
  3: "sm:grid-cols-3",
  4: "sm:grid-cols-4",
  5: "sm:grid-cols-5",
  6: "sm:grid-cols-6",
};

export const Grid: LayoutComponent = defineComponent({
  name: "Grid",
  description:
    "Responsive grid container. children is an array of registered components; columns is 1-6 (single column below the sm breakpoint); gap: none|xs|sm|md|lg|xl.",
  props: GridPropsSchema,
  component: ({ props, renderNode }) => (
    <div
      className={cn(
        "grid grid-cols-1",
        GRID_COLUMNS_CLASS[props.columns] ?? "sm:grid-cols-2",
        GAP_CLASS[props.gap ?? "md"],
      )}
    >
      {renderNode(props.children)}
    </div>
  ),
});

export const Card: LayoutComponent = defineComponent({
  name: "Card",
  description:
    "Grouped surface with optional title and description. children is an array of registered components.",
  props: CardPropsSchema,
  component: ({ props, renderNode }) => (
    <UiCard>
      {props.title !== undefined || props.description !== undefined ? (
        <CardHeader>
          {props.title !== undefined ? <CardTitle>{props.title}</CardTitle> : null}
          {props.description !== undefined ? (
            <CardDescription>{props.description}</CardDescription>
          ) : null}
        </CardHeader>
      ) : null}
      <CardContent>{renderNode(props.children)}</CardContent>
    </UiCard>
  ),
});
