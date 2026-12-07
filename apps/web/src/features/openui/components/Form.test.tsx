import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setAuthToken } from "@/lib/api";
import { GenerativeMessage } from "../GenerativeMessage";
import {
  FormPropsSchema,
  coerceFormValues,
  validateFieldValue,
  validateFormValues,
  type FormField,
} from "./Form";

const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000d1";

function mockFetchJson(status: number, body: unknown) {
  const fetchMock = vi.fn(async () => {
    return new Response(JSON.stringify(body), {
      status,
      headers: { "content-type": "application/json" },
    });
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

beforeEach(() => {
  setAuthToken("test-token");
});

afterEach(() => {
  vi.unstubAllGlobals();
});

const fields: FormField[] = [
  { name: "title", label: "Title", kind: "text", required: true, minLength: 3 },
  { name: "count", label: "Count", kind: "number", min: 1, max: 10 },
  { name: "code", label: "Code", kind: "text", pattern: "^[A-Z]+$" },
  { name: "color", label: "Color", kind: "select", options: ["red", "blue"] },
  { name: "agree", label: "Agree", kind: "checkbox", required: true },
];

describe("GUI-05 Form declarative validation (pure)", () => {
  it("enforces required, minLength, pattern, number bounds, options, and checkbox", () => {
    expect(validateFieldValue(fields[0], "")).toBe("Title is required");
    expect(validateFieldValue(fields[0], "ab")).toBe("Title must be at least 3 characters");
    expect(validateFieldValue(fields[0], "abc")).toBeNull();

    expect(validateFieldValue(fields[1], "")).toBeNull();
    expect(validateFieldValue(fields[1], "nope")).toBe("Count must be a number");
    expect(validateFieldValue(fields[1], 0)).toBe("Count must be at least 1");
    expect(validateFieldValue(fields[1], 11)).toBe("Count must be at most 10");
    expect(validateFieldValue(fields[1], 5)).toBeNull();

    expect(validateFieldValue(fields[2], "abc")).toBe("Code has an invalid format");
    expect(validateFieldValue(fields[2], "ABC")).toBeNull();

    expect(validateFieldValue(fields[3], "green")).toBe("Color has an invalid option");
    expect(validateFieldValue(fields[3], "red")).toBeNull();

    expect(validateFieldValue(fields[4], false)).toBe("Agree is required");
    expect(validateFieldValue(fields[4], true)).toBeNull();
  });

  it("collects one error per invalid field and coerces submitted values", () => {
    expect(
      validateFormValues(fields, { title: "", count: 99, code: "ABC", color: "red", agree: true }),
    ).toEqual({
      title: "Title is required",
      count: "Count must be at most 10",
    });

    expect(
      coerceFormValues(fields, { title: "Plan", count: "4", code: "ABC", color: "red", agree: true }),
    ).toEqual({ title: "Plan", count: 4, code: "ABC", color: "red", agree: true });
  });

  it("rejects unknown kinds and bad validation props at the schema", () => {
    expect(() =>
      FormPropsSchema.parse({ id: "f", fields: [{ name: "x", label: "X", kind: "upload" }] }),
    ).toThrow();
    expect(() =>
      FormPropsSchema.parse({
        id: "f",
        fields: [{ name: "x", label: "X", kind: "text", minLength: -1 }],
      }),
    ).toThrow();
  });
});

const formSource = [
  'root = Stack([form], "md")',
  'form = Form("project-form", [{name: "title", label: "Title", kind: "text", required: true, minLength: 3}, {name: "count", label: "Count", kind: "number", min: 1, max: 10}, {name: "agree", label: "Agree", kind: "checkbox", required: true}], @SubmitForm("project-form", {}))',
].join("\n");

describe("GUI-05 Form validation blocks submit and shows field errors", () => {
  it("shows field errors and does not dispatch SubmitForm while invalid", async () => {
    const onAction = vi.fn();
    const user = userEvent.setup();
    render(
      <GenerativeMessage
        response={formSource}
        isStreaming={false}
        messageId={MESSAGE_ID}
        onAction={onAction}
        throttleMs={0}
      />,
    );

    await user.click(screen.getByRole("button", { name: "Submit" }));

    expect(await screen.findByText("Title is required")).toBeVisible();
    expect(screen.getByText("Agree is required")).toBeVisible();
    expect(onAction).not.toHaveBeenCalled();

    const title = screen.getByLabelText(/Title/);
    expect(title).toHaveAttribute("aria-invalid", "true");
    expect(title).toHaveAttribute("aria-describedby", expect.stringContaining("error"));

    // Fixing one field clears its error; minLength then blocks again.
    await user.type(title, "ab");
    await user.click(screen.getByRole("button", { name: "Submit" }));
    expect(screen.getByText("Title must be at least 3 characters")).toBeVisible();
    expect(onAction).not.toHaveBeenCalled();

    await user.type(title, "c");
    await user.click(screen.getByLabelText(/Agree/));
    await user.click(screen.getByRole("button", { name: "Submit" }));

    await waitFor(() => expect(onAction).toHaveBeenCalled());
    const [, event] = onAction.mock.calls.at(-1) as unknown as [
      string,
      { type: string; params: { formId?: string; values?: Record<string, unknown> } },
    ];
    expect(event.type).toBe("SubmitForm");
    expect(event.params.formId).toBe("project-form");
    expect(event.params.values).toMatchObject({ title: "abc", agree: true });
    expect(screen.queryByText("Title is required")).toBeNull();
  });

  it("confirms a successful submit from the action result (local + host success)", async () => {
    mockFetchJson(200, {
      status: "ok",
      result: { formId: "project-form", values: { title: "Plan", agree: true }, status: "accepted" },
    });
    const user = userEvent.setup();
    render(
      <GenerativeMessage response={formSource} isStreaming={false} messageId={MESSAGE_ID} throttleMs={0} />,
    );

    await user.type(screen.getByLabelText(/Title/), "Plan");
    await user.click(screen.getByLabelText(/Agree/));
    await user.click(screen.getByRole("button", { name: "Submit" }));

    expect(await screen.findByText("Submitted")).toBeVisible();
    expect(await screen.findByTestId("generative-action-success")).toHaveTextContent(
      "Form project-form submitted.",
    );
  });
});
