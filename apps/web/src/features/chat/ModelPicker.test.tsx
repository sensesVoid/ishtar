import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { ModelPicker } from "@/features/chat/ModelPicker";
import type { ModelSummary, ProviderSummary } from "@/features/chat/types";

const providers: ProviderSummary[] = [
  { id: "opencode", name: "OpenCode", activation: "enabled", model_count: 2 },
  { id: "anthropic", name: "Anthropic", activation: "disabled", model_count: 1 },
];

const models: ModelSummary[] = [
  {
    provider_id: "opencode",
    model_id: "gpt-5",
    name: "GPT-5",
    tools: true,
    context_limit: 400_000,
    output_limit: 128_000,
    enabled: true,
  },
  {
    provider_id: "opencode",
    model_id: "deepseek-flash",
    name: "DeepSeek Flash",
    tools: false,
    context_limit: 128_000,
    output_limit: 8_192,
    enabled: true,
  },
  {
    provider_id: "anthropic",
    model_id: "claude-x",
    name: "Claude X",
    tools: true,
    context_limit: 200_000,
    output_limit: null,
    enabled: false,
  },
];

describe("ModelPicker", () => {
  it("groups models by provider with limits, tools badge, and disabled reasons", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    render(
      <ModelPicker providers={providers} models={models} value={null} onChange={onChange} />,
    );

    await user.click(screen.getByRole("button", { name: /Model:/ }));

    // Grouped by provider, in gateway order.
    expect(screen.getByText("OpenCode")).toBeVisible();
    expect(screen.getByText("Anthropic")).toBeVisible();
    const groups = [...document.querySelectorAll("ul")].map(
      (list) => list.textContent ?? "",
    );
    expect(groups[0]).toContain("GPT-5");
    expect(groups[1]).toContain("Claude X");

    // Limits and tools badge.
    expect(screen.getByText(/400k context/)).toBeVisible();
    expect(screen.getByText(/128k output/)).toBeVisible();
    expect(screen.getAllByText("Tools").length).toBeGreaterThan(0);

    // Disabled model stays visible with the provider reason and is not pickable.
    expect(screen.getByText("Provider disabled")).toBeVisible();
    const disabledButton = screen.getByRole("button", { name: /Claude X/ });
    expect(disabledButton).toBeDisabled();

    // Selecting an enabled model reports the ref and closes the panel.
    await user.click(screen.getByRole("button", { name: /DeepSeek Flash/ }));
    expect(onChange).toHaveBeenCalledWith({
      provider_id: "opencode",
      model_id: "deepseek-flash",
    });
    expect(screen.queryByTestId("model-picker-panel")).toBeNull();
  });

  it("filters models by search text across providers", async () => {
    const user = userEvent.setup();
    render(
      <ModelPicker providers={providers} models={models} value={null} onChange={vi.fn()} />,
    );

    await user.click(screen.getByRole("button", { name: /Model:/ }));
    await user.type(screen.getByLabelText("Filter models"), "deep");

    expect(screen.getByRole("button", { name: /DeepSeek Flash/ })).toBeVisible();
    expect(screen.queryByRole("button", { name: /GPT-5/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /Claude X/ })).toBeNull();
  });
});
