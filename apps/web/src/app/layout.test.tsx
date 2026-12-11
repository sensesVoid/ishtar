import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it } from "vitest";

import { Layout } from "@/app/layout";
import { renderWithProviders } from "@/test/render";

describe("app shell branding and dark mode", () => {
  beforeEach(() => {
    window.localStorage.clear();
    document.documentElement.classList.remove("dark");
  });

  it("shows the ISHTAR logo image next to the title", () => {
    renderWithProviders(<Layout />);

    const title = screen.getByText("ISHTAR");
    const logo = title.parentElement?.querySelector("img");
    expect(logo).toHaveAttribute("src", "/Ishtar.png");
    expect(logo).toHaveAttribute("alt", "");
  });

  it("toggles and persists dark mode", async () => {
    const user = userEvent.setup();
    renderWithProviders(<Layout />);

    await user.click(screen.getByRole("button", { name: "Switch to dark mode" }));

    expect(document.documentElement).toHaveClass("dark");
    expect(window.localStorage.getItem("ishtar-theme")).toBe("dark");

    await user.click(screen.getByRole("button", { name: "Switch to light mode" }));

    expect(document.documentElement).not.toHaveClass("dark");
    expect(window.localStorage.getItem("ishtar-theme")).toBe("light");
  });

  it("restores persisted dark mode", () => {
    window.localStorage.setItem("ishtar-theme", "dark");
    renderWithProviders(<Layout />);
    expect(document.documentElement).toHaveClass("dark");
  });
});
