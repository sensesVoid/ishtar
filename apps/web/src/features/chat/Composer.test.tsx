import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";

import { Composer } from "@/features/chat/Composer";

describe("GUI-06 Composer output mode", () => {
  it("defaults to text mode and sends text", async () => {
    const user = userEvent.setup();
    const onSend = vi.fn(async () => {});
    render(<Composer streaming={false} onSend={onSend} onStop={async () => {}} />);

    await user.type(screen.getByRole("textbox", { name: "Message" }), "hello");
    await user.click(screen.getByRole("button", { name: "Send message" }));

    expect(onSend).toHaveBeenCalledWith("hello", "text");
  });

  it("sends openui mode after selecting Generative UI", async () => {
    const user = userEvent.setup();
    const onSend = vi.fn(async () => {});
    render(<Composer streaming={false} onSend={onSend} onStop={async () => {}} />);

    await user.click(screen.getByTestId("output-mode-openui"));
    expect(screen.getByTestId("output-mode-openui")).toHaveAttribute("aria-pressed", "true");

    await user.type(screen.getByRole("textbox", { name: "Message" }), "Build a dashboard");
    await user.click(screen.getByRole("button", { name: "Send message" }));

    expect(onSend).toHaveBeenCalledWith("Build a dashboard", "openui");
  });
});
